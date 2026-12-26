use super::*;
use crate::schema::{retry_locked, storage_error};

impl Instance {
    pub fn get_database_compat_level(&self, name: &str) -> Result<i32, SqlError> {
        let dbs = self.list_databases()?;
        dbs.into_iter()
            .find(|(_, n, ..)| n.eq_ignore_ascii_case(name))
            .map(|(_, _, _, level, _)| level)
            .ok_or_else(|| SqlError::database_not_found(name))
    }

    pub fn database_collation(&self, name: &str) -> Result<&'static CollationInfo, SqlError> {
        let dbs = self.list_databases()?;
        let row = dbs.iter().find(|(_, n, ..)| n.eq_ignore_ascii_case(name)).ok_or_else(|| SqlError::database_not_found(name))?;
        Ok(CollationInfo::find(&row.4).unwrap_or_else(CollationInfo::server))
    }

    /// Existing columns keep their collation.
    pub fn set_database_collation(&self, name: &str, collation: &'static CollationInfo) -> Result<(), SqlError> {
        let canonical = self.resolve_database_name(name)?.ok_or_else(|| SqlError::database_not_found(name))?;
        let master = self.open_internal_master_db()?;
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(&canonical, "sa")));
        let _guard = self.catalog_lock.lock();
        let conn = self.open_raw_db(&canonical, rt)?;
        retry_locked(|| store_database_collation(&conn, collation.name))?;
        self.record_collation(&master, &canonical, collation.name)?;
        let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
        let dbs = retry_locked(|| self.list_databases_from(&master))?;
        sync_databases_cache(&master, &dbs)?;
        *self.databases_cache.write() = Some((ver, dbs));
        self.initialized_dbs.lock().insert("master".to_string(), ver);
        self.bump_db_schema_version(&canonical);
        Ok(())
    }

    pub(super) fn record_collation(&self, master: &Connection, name: &str, collation: &str) -> Result<(), SqlError> {
        retry_locked(|| master.execute(
            "UPDATE __master_databases SET collation_name = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![collation, name],
        ).map_err(storage_error))?;
        Ok(())
    }

    /// The highest compatibility level that a database can have.
    pub fn last_compat_level(&self) -> i32 {
        match self.sql_version() {
            pockettsql_types::SqlServerVersion::AzureSql => 170,
            version => version.default_compat_level(),
        }
    }

    pub fn set_database_compat_level(&self, name: &str, level: i32) -> Result<(), SqlError> {
        let last = self.last_compat_level();
        if level % 10 != 0 || !(100..=last).contains(&level) {
            let known = (100..last).step_by(10).map(|level| level.to_string()).collect::<Vec<_>>().join(", ");
            return Err(SqlError::new(15048, 16, 1, format!(
                "Valid values of the database compatibility level are {known}{} or {last}.", if last > 160 { "," } else { "" })));
        }
        let master = self.open_internal_master_db()?;
        let _guard = self.catalog_lock.lock();
        let updated = retry_locked(|| {
            master
                .execute(
                    "UPDATE __master_databases SET compatibility_level = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![level, name],
                )
                .map_err(storage_error)
        })?;
        if updated == 0 {
            return Err(SqlError::database_not_found(name));
        }
        let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
        let dbs = retry_locked(|| self.list_databases_from(&master))?;
        sync_databases_cache(&master, &dbs)?;
        *self.databases_cache.write() = Some((ver, dbs));
        self.initialized_dbs.lock().insert("master".to_string(), ver);
        self.bump_db_schema_version(name);
        Ok(())
    }

    pub fn set_database_snapshot_options(
        &self,
        name: &str,
        allow_snapshot: Option<bool>,
        rcsi: Option<bool>,
    ) -> Result<(), SqlError> {
        let canonical = self
            .resolve_database_name(name)?
            .ok_or_else(|| SqlError::database_not_found(name))?;
        let flag = |key: &str, on: Option<bool>| on.map(|on| (key.to_owned(), i32::from(on).to_string()));
        let options: Vec<_> = flag("snapshot_isolation_state", allow_snapshot).into_iter()
            .chain(flag("is_read_committed_snapshot_on", rcsi)).collect();
        self.set_database_options(&canonical, &options)
    }

    /// State 6 of `sys.databases` is OFFLINE.
    pub fn require_online(&self, name: &str) -> Result<(), SqlError> {
        if self.database_options.get(name, "state").as_deref() == Some("6") {
            return Err(SqlError::new(942, 14, 4, format!("Database '{name}' cannot be opened because it is offline.")));
        }
        Ok(())
    }

    pub fn create_database(&self, name: &str) -> Result<(), SqlError> {
        self.create_database_with(name, pockettsql_types::DEFAULT_COLLATION)
    }

    pub fn create_database_with(&self, name: &str, collation: &str) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        let _guard = self.catalog_lock.lock();
        let existing: Option<String> = retry_locked(|| {
            master
            .query_row(
                "SELECT name FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)
        })?;
        if existing.is_some() {
            return Err(SqlError::database_already_exists(name));
        }

        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        let def_compat = self.sql_version().default_compat_level();
        let storage = retry_locked(|| self.allocate_storage_key(&master, name))?;
        let db_rt = RuntimeSlot::new(Arc::new(RwLock::new(SessionRuntimeInfo::new(name, "sa"))));
        let conn = self.open_storage_db(name, db_rt, storage.clone(), true)?;
        if matches!(self.mode, StorageMode::Directory(_)) {
            conn.execute_batch("PRAGMA journal_mode = WAL;")
                .map_err(storage_error)?;
        }
        initialize_db_catalog(&conn)?;
        store_database_collation(&conn, collation)?;
        let mut keys = self.storage_keys.write();
        crate::schema::catalog_transaction(&master, |master| {
        master
            .execute(
                "INSERT INTO __master_databases (name, create_date, compatibility_level, collation_name) VALUES (?1, ?2, ?3, ?4)",
                params![name, now, def_compat, collation],
            )
            .map_err(storage_error)?;

            master.execute("INSERT INTO __master_storage VALUES (last_insert_rowid(), ?1)", [&storage])
                .map_err(storage_error)?;
            let dbs = self.list_databases_from(master)?;
            sync_databases_cache(&conn, &dbs)
        })?;
        keys.insert(name.to_ascii_lowercase(), storage);
        drop(keys);
        let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
        let dbs = retry_locked(|| self.list_databases_from(&master))?;
        sync_databases_cache(&master, &dbs)?;
        *self.databases_cache.write() = Some((ver, dbs));
        let mut init_map = self.initialized_dbs.lock();
        init_map.insert(name.to_ascii_lowercase(), ver);
        init_map.insert("master".to_string(), ver);
        drop(init_map);
        conn.close().map_err(|(_, e)| {
            SqlError::internal(format!("create_database failed closing conn for '{name}': {e}"))
        })?;
        Ok(())
    }

    pub fn drop_database(&self, name: &str, if_exists: bool) -> Result<(), SqlError> {
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "master" | "tempdb" | "model" | "msdb"
        ) {
            return Err(SqlError::new(3708, 16, 4, format!(
                "Cannot drop the database '{name}' because it is a system database.")));
        }
        let _restore = self.exclude_restore()?;
        let master = self.open_internal_master_db()?;
        let key = name.to_ascii_lowercase();
        let mut phases = self.restoring_dbs.write();
        if self.has_database_users(&key) {
            return Err(SqlError::new(3702, 16, 1,
                format!("Cannot drop database \"{name}\" because it is currently in use.")));
        }
        let _guard = self.catalog_lock.lock();
        let Some(safe) = self.storage_key(&key) else {
            return if if_exists { Ok(()) } else { Err(SqlError::database_not_found(name)) };
        };
        // Only retire filegroups referenced by this database's own catalog.
        // A matching filename in the directory is not evidence of ownership.
        let mut files = Vec::new();
        if let StorageMode::Directory(dir) = &self.mode {
            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(name, "sa")));
            let conn = self.open_raw_db(name, rt)?;
            for fg in Self::catalog_filegroups(&conn)? {
                if let Some((alias, path)) = self.shard_db_spec(name, &fg)
                    && alias != "main" {
                    files.push(path);
                }
            }
            files.push(dir.join(format!("{safe}.db")));
        }
        let deleted = retry_locked(|| {
            master.execute(
                "DELETE FROM __master_database_options WHERE database_id IN
                    (SELECT database_id FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS)", [name])
                .map_err(storage_error)?;
            master
                .execute(
                    "DELETE FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![name],
                )
                .map_err(storage_error)
        })?;

        if deleted == 0 {
            if if_exists {
                return Ok(());
            }
            return Err(SqlError::database_not_found(name));
        }

        phases.remove(&key);
        self.sequences.forget_database(&key);
        self.snapshot_manager.retire_database(&key, None);
        self.database_options.forget(&key);
        self.log_backup_watermarks.write().remove(&key);
        self.write_coordinator.close_db(name);
        self.evict_checkpoint_conn(name);
        self.clear_query_store(name);
        self.db_catalog_caches.write().remove(&key);
        // Keep the epoch monotonic so shared plans cannot match a recreated database.
        self.storage_keys.write().remove(&key);
        self.initialized_dbs.lock().remove(&key);
        self.synced_servers_dbs.lock().remove(&key);
        self.mem_anchors.lock().remove(&safe);
        let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
        let dbs = retry_locked(|| self.list_databases_from(&master))?;
        sync_databases_cache(&master, &dbs)?;
        *self.databases_cache.write() = Some((ver, dbs));
        self.initialized_dbs.lock().insert("master".to_string(), ver);
        self.bump_db_schema_version(name);
        for file in files {
            crate::aes_vfs::unregister_encrypted_db_path(&file);
            crate::shared_mmap_vfs::evict_path(&file);
            for ext in ["db", "db-wal", "db-shm", "db-journal"] {
                remove_file_retry(&file.with_extension(ext))?;
            }
        }
        Ok(())
    }

    pub fn set_database_owner(&self, db_name: &str, owner: &str) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        let changed = retry_locked(|| {
            master
                .execute(
                    "UPDATE __master_databases SET owner_name = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![owner, db_name],
                )
                .map_err(storage_error)
        })?;
        if changed == 0 {
            return Err(SqlError::database_not_found(db_name));
        }
        Ok(())
    }

    pub fn rename_database(&self, old_name: &str, new_name: &str) -> Result<(), SqlError> {
        if matches!(
            old_name.to_ascii_lowercase().as_str(),
            "master" | "tempdb" | "model" | "msdb"
        ) {
            return Err(SqlError::new(
                15051,
                16,
                1,
                format!("Cannot rename system database '{old_name}'."),
            ));
        }
        if new_name.trim().is_empty() {
            return Err(SqlError::invalid_syntax("Invalid new database name."));
        }
        let _restore = self.exclude_restore()?;
        let master = self.open_internal_master_db()?;
        let exists_old: Option<String> = retry_locked(|| {
            master
            .query_row(
                "SELECT name FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![old_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)
        })?;
        let Some(canonical_old) = exists_old else {
            return Err(SqlError::database_not_found(old_name));
        };
        let exists_new: Option<String> = retry_locked(|| {
            master
            .query_row(
                "SELECT name FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![new_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)
        })?;
        if exists_new.is_some() {
            return Err(SqlError::new(
                1801,
                16,
                3,
                format!("Database '{new_name}' already exists."),
            ));
        }

        let old_key = canonical_old.to_ascii_lowercase();
        let new_key = new_name.to_ascii_lowercase();
        let phases = self.restoring_dbs.write();
        if phases.contains_key(&old_key) || self.has_database_users(&old_key) {
            return Err(SqlError::new(5030, 16, 1,
                format!("The database {canonical_old} could not be exclusively locked to perform the operation.")));
        }
        self.write_coordinator.close_db(&canonical_old);
        self.evict_checkpoint_conn(&canonical_old);
        self.clear_query_store(&canonical_old);
        self.db_catalog_caches.write().remove(&old_key);
        self.bump_db_schema_version(&old_key);
        let _guard = self.catalog_lock.lock();
        self.initialized_dbs.lock().remove(&old_key);
        self.synced_servers_dbs.lock().remove(&old_key);

        let mut keys = self.storage_keys.write();
        let storage = keys.get(&old_key).cloned().ok_or_else(|| SqlError::database_not_found(&canonical_old))?;
        retry_locked(|| {
            master
                .execute(
                    "UPDATE __master_databases SET name = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![new_name, canonical_old],
                )
                .map_err(storage_error)
        })?;
        keys.remove(&old_key);
        keys.insert(new_key.clone(), storage);
        drop(keys);
        self.log_backup_watermarks.write().remove(&old_key);
        self.sequences.rename_database(&old_key, &new_key);
        let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
        let dbs = retry_locked(|| self.list_databases_from(&master))?;
        sync_databases_cache(&master, &dbs)?;
        *self.databases_cache.write() = Some((ver, dbs));
        self.snapshot_manager.retire_database(&old_key, Some(new_key.clone()));
        self.database_options.rename(&old_key, &new_key);
        self.bump_db_schema_version(new_name);
        Ok(())
    }

    /// Continue the counters of a database that this process has not opened.
    pub(super) fn load_sequences(&self, db: &str, conn: &Connection) -> Result<(), SqlError> {
        let mut stmt = conn.prepare(
            "SELECT s.name, q.name, q.current_value, q.increment_by, q.min_value, q.max_value, q.is_cycling, q.has_started,
                iif(q.is_cached, coalesce(q.cache_size, 50), 1)
             FROM __sys_sequences q JOIN __sys_schemas s ON s.schema_id = q.schema_id").map_err(storage_error)?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
            SequenceState::new(r.get(2)?, r.get(3)?,
                r.get::<_, Option<i64>>(4)?.unwrap_or(i64::MIN), r.get::<_, Option<i64>>(5)?.unwrap_or(i64::MAX))
                .with(r.get(6)?, r.get(7)?, r.get(8)?)))).map_err(storage_error)?;
        for row in rows {
            let (schema, name, state) = row.map_err(storage_error)?;
            self.sequences.insert(sequence_key(db, &schema, &name), state);
        }
        Ok(())
    }

    pub(super) fn initialize_storage_catalog(&self, name: &str, conn: &Connection) -> Result<(), SqlError> {
        // Attach before BEGIN so the catalog migration covers every storage file.
        if matches!(self.mode, StorageMode::Directory(_)) && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('__sys_tables','main') WHERE name='filegroup')",
            [], |r| r.get::<_, bool>(0),
        ).map_err(storage_error)? {
            self.attach_existing_filegroups(name, conn)?;
        }
        initialize_db_catalog(conn)?;
        self.load_sequences(name, conn)
    }

    fn ensure_db_initialized(&self, canonical: &str, conn: &Connection) -> Result<(), SqlError> {
        let key = canonical.to_ascii_lowercase();
        let target_ver = self.db_catalog_version.load(Ordering::Acquire);
        if self.initialized_dbs.lock().get(&key).copied() == Some(target_ver) {
            return Ok(());
        }
        let _guard = self.catalog_lock.lock();
        let target_ver = self.db_catalog_version.load(Ordering::Acquire);
        let prev = self.initialized_dbs.lock().get(&key).copied();
        if prev == Some(target_ver) {
            return Ok(());
        }
        if prev.is_none() {
            if matches!(self.mode, StorageMode::Directory(_)) {
                let cur_mode: String = conn
                    .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                    .unwrap_or_default();
                if !cur_mode.eq_ignore_ascii_case("wal") {
                    conn.execute_batch("PRAGMA journal_mode = WAL;")
                        .map_err(storage_error)?;
                }
            }
            self.initialize_storage_catalog(canonical, conn)?;
            if key == "msdb" {
                initialize_msdb_agent_tables(conn)?;
            }
        }
        let dbs = self.list_databases()?;
        sync_databases_cache(conn, &dbs)?;
        sync_server_principals_cache(conn, &self.server_principal_rows())?;
        self.initialized_dbs.lock().insert(key, target_ver);
        Ok(())
    }

    #[inline]
    pub fn db_catalog_version(&self) -> u64 {
        self.db_catalog_version.load(Ordering::Acquire)
    }

    #[inline]
    pub fn db_catalog_version_relaxed(&self) -> u64 {
        self.db_catalog_version.load(Ordering::Relaxed)
    }

    pub fn sync_db_cache_if_stale(&self, canonical: &str, conn: &Connection) -> Result<u64, SqlError> {
        let key = canonical.to_ascii_lowercase();
        let target_ver = self.db_catalog_version.load(Ordering::Acquire);
        if self.initialized_dbs.lock().get(&key).copied() == Some(target_ver) {
            return Ok(target_ver);
        }
        let _guard = self.catalog_lock.lock();
        let target_ver = self.db_catalog_version.load(Ordering::Acquire);
        if self.initialized_dbs.lock().get(&key).copied() == Some(target_ver) {
            return Ok(target_ver);
        }
        let dbs = self.list_databases()?;
        sync_databases_cache(conn, &dbs)?;
        sync_server_principals_cache(conn, &self.server_principal_rows())?;
        self.initialized_dbs.lock().insert(key, target_ver);
        Ok(target_ver)
    }

    pub fn sync_connection_db_cache(&self, conn: &Connection) -> Result<(), SqlError> {
        let dbs = self.list_databases()?;
        sync_databases_cache(conn, &dbs)?;
        sync_server_principals_cache(conn, &self.server_principal_rows())
    }

    pub fn open_database_connection(
        &self,
        db_name: &str,
        runtime: Arc<RwLock<SessionRuntimeInfo>>,
    ) -> Result<(String, Connection), SqlError> {
        self.open_database_connection_inner(db_name, RuntimeSlot::new(runtime), false)
    }

    pub fn open_database_connection_with_slot(
        &self,
        db_name: &str,
        runtime: RuntimeSlot,
    ) -> Result<(String, Connection), SqlError> {
        self.open_database_connection_inner(db_name, runtime, false)
    }

    pub fn open_database_connection_bypass_restoring(
        &self,
        db_name: &str,
        runtime: Arc<RwLock<SessionRuntimeInfo>>,
    ) -> Result<(String, Connection), SqlError> {
        self.open_database_connection_inner(db_name, RuntimeSlot::new(runtime), true)
    }

    pub fn open_database_connection_bypass_restoring_with_slot(
        &self,
        db_name: &str,
        runtime: RuntimeSlot,
    ) -> Result<(String, Connection), SqlError> {
        self.open_database_connection_inner(db_name, runtime, true)
    }

    fn open_database_connection_inner(
        &self,
        db_name: &str,
        runtime: RuntimeSlot,
        bypass_restoring: bool,
    ) -> Result<(String, Connection), SqlError> {
        let dbs = self.list_databases()?;
        let (_, canonical, _, compat, collation) = dbs
            .into_iter()
            .find(|(_, n, ..)| n.eq_ignore_ascii_case(db_name))
            .ok_or_else(|| SqlError::database_not_found(db_name))?;
        if !bypass_restoring && self.is_database_restoring(&canonical) {
            return Err(SqlError::new(
                927,
                14,
                2,
                format!("Database '{canonical}' cannot be opened. It is in the middle of a restore."),
            ));
        }
        self.require_online(&canonical)?;
        runtime.with_write(|rt_w| {
            rt_w.db_name = canonical.clone();
            rt_w.database_options = Arc::clone(&self.database_options);
            rt_w.server_version = self.sql_version();
            rt_w.compat_level = compat;
            rt_w.collation = CollationInfo::find(&collation).unwrap_or_else(CollationInfo::server);
        });
        let conn = self.open_raw_db_with_slot(&canonical, runtime)?;
        self.ensure_db_initialized(&canonical, &conn)?;
        self.attach_existing_filegroups(&canonical, &conn)?;
        let _ = self.sync_connection_servers_cache_if_stale(&canonical, &conn);
        Ok((canonical, conn))
    }

    pub fn set_linked_server_client(&self, client: Option<Arc<dyn LinkedServerClient>>) {
        *self.linked_server_client.write() = client;
    }

    pub fn linked_server_client(&self) -> Option<Arc<dyn LinkedServerClient>> {
        self.linked_server_client.read().clone()
    }

    fn invalidate_linked_servers_cache(&self) {
        self.linked_servers_version.fetch_add(1, Ordering::AcqRel);
        *self.linked_servers_cache.write() = None;
    }

    pub fn add_linked_server(
        &self,
        name: &str,
        product: &str,
        provider: &str,
        data_source: &str,
        catalog: Option<&str>,
    ) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        retry_locked(|| {
            master
                .execute(
                    "INSERT OR REPLACE INTO __master_linked_servers (name, product, provider, data_source, catalog) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![name, product, provider, data_source, catalog],
                )
                .map_err(storage_error)
        })?;
        self.invalidate_linked_servers_cache();
        Ok(())
    }

    pub fn set_linked_server_login(
        &self,
        server_name: &str,
        rmt_user: Option<&str>,
        rmt_password: Option<&str>,
    ) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        let changed = retry_locked(|| {
            master
                .execute(
                    "UPDATE __master_linked_servers SET rmt_user = ?1, rmt_password = ?2 WHERE name = ?3 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![rmt_user, rmt_password, server_name],
                )
                .map_err(storage_error)
        })?;
        if changed == 0 {
            return Err(SqlError::new(
                15015,
                16,
                1,
                format!("The server '{server_name}' does not exist."),
            ));
        }
        self.invalidate_linked_servers_cache();
        Ok(())
    }

    pub fn drop_linked_server(&self, server_name: &str) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        let changed = retry_locked(|| {
            master
                .execute(
                    "DELETE FROM __master_linked_servers WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![server_name],
                )
                .map_err(storage_error)
        })?;
        if changed == 0 {
            return Err(SqlError::new(
                15015,
                16,
                1,
                format!("The server '{server_name}' does not exist."),
            ));
        }
        self.invalidate_linked_servers_cache();
        Ok(())
    }

    pub fn drop_linked_server_login(&self, server_name: &str) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        let changed = retry_locked(|| {
            master
                .execute(
                    "UPDATE __master_linked_servers SET rmt_user = NULL, rmt_password = NULL WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![server_name],
                )
                .map_err(storage_error)
        })?;
        if changed == 0 {
            return Err(SqlError::new(
                15015,
                16,
                1,
                format!("The server '{server_name}' does not exist."),
            ));
        }
        self.invalidate_linked_servers_cache();
        Ok(())
    }

    pub fn set_linked_server_option(
        &self,
        server_name: &str,
        opt_name: &str,
        opt_value: bool,
    ) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        let cur_json: Option<String> = master
            .query_row(
                "SELECT COALESCE(options_json, '{}') FROM __master_linked_servers WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![server_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let Some(raw) = cur_json else {
            return Err(SqlError::new(
                15015,
                16,
                1,
                format!("The server '{server_name}' does not exist."),
            ));
        };
        let mut map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&raw).unwrap_or_default();
        map.insert(
            opt_name.trim().to_ascii_lowercase(),
            serde_json::Value::Bool(opt_value),
        );
        let next = serde_json::Value::Object(map).to_string();
        retry_locked(|| {
            master
                .execute(
                    "UPDATE __master_linked_servers SET options_json = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![next, server_name],
                )
                .map_err(storage_error)
        })?;
        self.invalidate_linked_servers_cache();
        Ok(())
    }

    pub fn get_linked_server(&self, server_name: &str) -> Result<Option<LinkedServerConfig>, SqlError> {
        let linked = self.list_linked_servers()?;
        Ok(linked
            .into_iter()
            .find(|srv| srv.name.eq_ignore_ascii_case(server_name)))
    }

    pub(super) fn list_linked_servers_from(
        &self,
        master: &Connection,
    ) -> Result<Vec<LinkedServerConfig>, SqlError> {
        let mut st = master
            .prepare("SELECT server_id, name, product, provider, data_source, catalog, rmt_user, rmt_password FROM __master_linked_servers ORDER BY server_id")
            .map_err(storage_error)?;
        let mut rows = st.query([]).map_err(storage_error)?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().map_err(storage_error)? {
            out.push(LinkedServerConfig {
                server_id: r.get(0).map_err(storage_error)?,
                name: r.get(1).map_err(storage_error)?,
                product: r.get(2).map_err(storage_error)?,
                provider: r.get(3).map_err(storage_error)?,
                data_source: r.get(4).map_err(storage_error)?,
                catalog: r.get(5).map_err(storage_error)?,
                rmt_user: r.get(6).map_err(storage_error)?,
                rmt_password: r.get(7).map_err(storage_error)?,
            });
        }
        Ok(out)
    }

    pub fn list_linked_servers(&self) -> Result<Vec<LinkedServerConfig>, SqlError> {
        let cur_ver = self.linked_servers_version.load(Ordering::Acquire);
        if let Some((ver, rows)) = self.linked_servers_cache.read().as_ref()
            && *ver == cur_ver
        {
            return Ok(rows.clone());
        }
        let master = self.open_internal_master_db()?;
        let out = retry_locked(|| self.list_linked_servers_from(&master))?;
        let post_ver = self.linked_servers_version.load(Ordering::Acquire);
        if post_ver == cur_ver {
            *self.linked_servers_cache.write() = Some((cur_ver, out.clone()));
        }
        Ok(out)
    }

    fn sync_connection_servers_cache_if_stale(
        &self,
        canonical: &str,
        conn: &Connection,
    ) -> Result<(), SqlError> {
        let key = canonical.to_ascii_lowercase();
        let target_ver = self.linked_servers_version.load(Ordering::Acquire);
        if self.synced_servers_dbs.lock().get(&key).copied() == Some(target_ver) {
            return Ok(());
        }
        self.sync_connection_servers_cache(conn)?;
        self.synced_servers_dbs.lock().insert(key, target_ver);
        Ok(())
    }

    pub fn sync_connection_servers_cache(&self, conn: &Connection) -> Result<(), SqlError> {
        let mut rows = vec![(
            0i64,
            "pockettsql".to_string(),
            "SQL Server".to_string(),
            "SQLNCLI".to_string(),
            "localhost".to_string(),
            None,
            false,
        )];
        let linked = self.list_linked_servers()?;
        let login_rows: Vec<(i64, i64, bool, Option<String>)> = linked
            .iter()
            .map(|srv| (srv.server_id, 0i64, srv.rmt_user.is_none(), srv.rmt_user.clone()))
            .collect();
        for srv in linked {
            rows.push((
                srv.server_id,
                srv.name,
                srv.product,
                srv.provider,
                srv.data_source,
                srv.catalog,
                true,
            ));
        }
        sync_servers_cache(conn, &rows)?;
        sync_linked_logins_cache(conn, &login_rows)
    }

    pub fn shard_db_spec(&self, db_name: &str, filegroup: &str) -> Option<(String, PathBuf)> {
        let StorageMode::Directory(dir) = &self.mode else {
            return None;
        };
        let safe_db = self.storage_key(db_name)?;
        if filegroup.eq_ignore_ascii_case("PRIMARY") || filegroup.trim().is_empty() {
            Some(("main".to_string(), dir.join(format!("{safe_db}.db"))))
        } else {
            let safe_fg = sanitize_db_filename(&filegroup.to_ascii_lowercase());
            Some((
                format!("fg_{safe_fg}"),
                dir.join(format!("{safe_db}__fg_{safe_fg}.db")),
            ))
        }
    }

    pub fn ensure_filegroup_attached(
        &self,
        db_name: &str,
        conn: &Connection,
        filegroup: &str,
    ) -> Result<Option<String>, SqlError> {
        if filegroup.eq_ignore_ascii_case("PRIMARY") || filegroup.trim().is_empty() {
            return Ok(None);
        }
        let Some((alias, path)) = self.shard_db_spec(db_name, filegroup) else {
            return Ok(None);
        };
        let mut already = false;
        if let Ok(mut st) = conn.prepare("PRAGMA database_list")
            && let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1))
        {
            for n in rows.flatten() {
                if n.eq_ignore_ascii_case(&alias) {
                    already = true;
                    break;
                }
            }
        }
        if !already {
            let main_encrypted = self.is_user_db_marked_tde(db_name).unwrap_or(false);
            if main_encrypted
                && let Some(mk) = self.tde_master_key()
            {
                let aes_key = crate::tde::derive_key_256(&mk);
                crate::aes_vfs::ensure_aes_vfs_registered();
                crate::aes_vfs::register_encrypted_db_path(&path, aes_key);
                if let Ok(shard_conn) = Connection::open_with_flags_and_vfs(
                    &path,
                    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
                    crate::aes_vfs::AES_VFS_NAME,
                ) {
                    let _ = shard_conn.execute_batch("PRAGMA journal_mode = WAL;");
                }
            } else if let Ok(shard_conn) = Connection::open(&path) {
                let _ = shard_conn.execute_batch("PRAGMA journal_mode = WAL;");
            }
            let escaped = path.to_string_lossy().replace('\'', "''");
            let alias_esc = alias.replace('"', "\"\"");
            conn.execute_batch(&format!("ATTACH DATABASE '{escaped}' AS \"{alias_esc}\""))
                .map_err(|e| SqlError::internal(format!("Failed to attach filegroup '{filegroup}': {e}")))?;
        }
        Ok(Some(alias))
    }

    pub(super) fn catalog_filegroups(conn: &Connection) -> Result<Vec<String>, SqlError> {
        let mut stmt = conn
            .prepare("SELECT DISTINCT filegroup FROM __sys_tables WHERE LOWER(filegroup) != 'primary'")
            .map_err(storage_error)?;
        stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(storage_error)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(storage_error)
    }

    fn attach_existing_filegroups(&self, db_name: &str, conn: &Connection) -> Result<(), SqlError> {
        if !matches!(self.mode, StorageMode::Directory(_)) {
            return Ok(());
        }
        for fg in Self::catalog_filegroups(conn)? {
            if let Some((_, path)) = self.shard_db_spec(db_name, &fg)
                && !path.is_file()
            {
                return Err(SqlError::internal(format!("Missing storage for filegroup '{fg}'.")));
            }
            self.ensure_filegroup_attached(db_name, conn, &fg)?;
        }
        Ok(())
    }

    pub fn db_attach_spec(&self, db_name: &str) -> Result<(String, String), SqlError> {
        let canonical = self
            .resolve_database_name(db_name)?
            .ok_or_else(|| SqlError::database_not_found(db_name))?;
        let key = self.storage_key(&canonical).ok_or_else(|| SqlError::database_not_found(&canonical))?;
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(canonical.clone(), "sa")));
        let conn = self.open_raw_db(&canonical, rt)?;
        self.ensure_db_initialized(&canonical, &conn)?;
        drop(conn);
        let dsn = match &self.mode {
            StorageMode::Memory { instance_tag } => memory_db_uri(instance_tag, &key),
            StorageMode::Directory(dir) => {
                let safe = key;
                dir.join(format!("{safe}.db")).to_string_lossy().into_owned()
            }
        };
        Ok((canonical, dsn))
    }

    pub fn parallel_read_db_path(&self, db_name: &str) -> Option<PathBuf> {
        let StorageMode::Directory(dir) = &self.mode else {
            return None;
        };
        let safe = self.storage_key(db_name)?;
        let path = dir.join(format!("{safe}.db"));
        if crate::aes_vfs::is_registered_encrypted_path(&path) || !path.exists() {
            return None;
        }
        Some(path)
    }


}
