use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use chrono::Utc;
use pockettsql_types::{ColumnCryptoMeta, ResultSet, SqlError, SqlServerVersion};
use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::applock::AppLockRegistry;
use crate::broker::BrokerRegistry;
use crate::functions::{
    SequenceState, ServerPrincipalsSnapshot, SessionRuntimeInfo, register_sqlite_extensions,
};
use crate::locks::{LockManager, SnapshotManager};
use crate::replication::{ReplicationHook, WalArchiver};
use crate::schema::{
    ModuleMeta, SecurityPolicyMeta, TableMeta, TemporalMeta, TriggerMeta, ensure_schema,
    initialize_db_catalog, initialize_msdb_agent_tables, sync_databases_cache,
    sync_linked_logins_cache, sync_server_principals_cache, sync_servers_cache,
};
use crate::writer::WriteCoordinator;

#[derive(Debug, Clone)]
pub enum StorageMode {
    Memory { instance_tag: String },
    Directory(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    Full,
    #[default]
    Normal,
}

#[derive(Debug, Clone, Copy)]
pub struct StorageConfig {
    pub synchronous: SyncMode,
    pub cache_size_kb: i64,
    pub wal_autocheckpoint: i64,
    pub group_commit_window_us: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            synchronous: SyncMode::Normal,
            cache_size_kb: -1024,
            wal_autocheckpoint: 1000,
            group_commit_window_us: 1000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileIoPolicy {
    pub allow_file_io: bool,
    pub backup_dir: Option<PathBuf>,
    pub bulk_dir: Option<PathBuf>,
}

impl Default for FileIoPolicy {
    fn default() -> Self {
        Self {
            allow_file_io: true,
            backup_dir: None,
            bulk_dir: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LinkedServerConfig {
    pub server_id: i64,
    pub name: String,
    pub product: String,
    pub provider: String,
    pub data_source: String,
    pub catalog: Option<String>,
    pub rmt_user: Option<String>,
    pub rmt_password: Option<String>,
}

pub trait LinkedServerClient: Send + Sync {
    fn execute_query(&self, cfg: &LinkedServerConfig, sql: &str) -> Result<ResultSet, SqlError>;
}

pub type SequenceRegistry = Arc<Mutex<HashMap<(String, String, String), SequenceState>>>;

pub struct QueryStoreEntry {
    pub count_executions: AtomicU64,
    pub total_duration_us: AtomicU64,
    pub last_duration_us: AtomicU64,
    pub last_exec_epoch_ms: AtomicU64,
    pub dirty: AtomicBool,
}

impl QueryStoreEntry {
    fn new(elapsed_us: u64, now_epoch_ms: u64) -> Self {
        Self {
            count_executions: AtomicU64::new(1),
            total_duration_us: AtomicU64::new(elapsed_us),
            last_duration_us: AtomicU64::new(elapsed_us),
            last_exec_epoch_ms: AtomicU64::new(now_epoch_ms),
            dirty: AtomicBool::new(true),
        }
    }
}

pub struct DbQueryStore {
    pub entries: RwLock<HashMap<String, Arc<QueryStoreEntry>>>,
    pub has_dirty: AtomicBool,
}

impl Default for DbQueryStore {
    fn default() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            has_dirty: AtomicBool::new(false),
        }
    }
}

impl DbQueryStore {
    pub fn record_fast(&self, sql: &str, elapsed_us: u64, now_epoch_ms: u64) {
        if let Some(entry) = self.entries.read().get(sql) {
            entry.count_executions.fetch_add(1, Ordering::Relaxed);
            entry.total_duration_us.fetch_add(elapsed_us, Ordering::Relaxed);
            entry.last_duration_us.store(elapsed_us, Ordering::Relaxed);
            entry.last_exec_epoch_ms.store(now_epoch_ms, Ordering::Relaxed);
            entry.dirty.store(true, Ordering::Release);
            self.has_dirty.store(true, Ordering::Release);
            return;
        }
        let mut entries = self.entries.write();
        if let Some(entry) = entries.get(sql) {
            entry.count_executions.fetch_add(1, Ordering::Relaxed);
            entry.total_duration_us.fetch_add(elapsed_us, Ordering::Relaxed);
            entry.last_duration_us.store(elapsed_us, Ordering::Relaxed);
            entry.last_exec_epoch_ms.store(now_epoch_ms, Ordering::Relaxed);
            entry.dirty.store(true, Ordering::Release);
            self.has_dirty.store(true, Ordering::Release);
            return;
        }
        if entries.len() >= 4096 {
            return;
        }
        entries.insert(
            sql.to_string(),
            Arc::new(QueryStoreEntry::new(elapsed_us, now_epoch_ms)),
        );
        self.has_dirty.store(true, Ordering::Release);
    }
}

#[derive(Debug, Default)]
pub struct DbCatalogCacheInner {
    pub schema_ver: u64,
    pub database_id: Option<u32>,
    pub synonyms: HashMap<(String, String), Option<String>>,
    pub tables: HashMap<(String, String), Option<Arc<TableMeta>>>,
    pub modules: HashMap<(String, String, Option<String>), Option<Arc<ModuleMeta>>>,
    pub rls_policies: HashMap<i64, Arc<[SecurityPolicyMeta]>>,
    pub crypto_maps: HashMap<i64, Arc<HashMap<String, ColumnCryptoMeta>>>,
    pub temporal_metas: HashMap<i64, Option<TemporalMeta>>,
    pub triggers: HashMap<i64, Arc<[TriggerMeta]>>,
    pub has_any_mstvf: Option<bool>,
    pub has_any_disabled_clustered: Option<bool>,
}

impl DbCatalogCacheInner {
    pub fn clear(&mut self, ver: u64) {
        self.schema_ver = ver;
        self.database_id = None;
        self.synonyms.clear();
        self.tables.clear();
        self.modules.clear();
        self.rls_policies.clear();
        self.crypto_maps.clear();
        self.temporal_metas.clear();
        self.triggers.clear();
        self.has_any_mstvf = None;
        self.has_any_disabled_clustered = None;
    }
}

#[derive(Debug)]
pub struct DbCatalogCache {
    pub schema_ver: AtomicU64,
    pub inner: RwLock<DbCatalogCacheInner>,
}

impl DbCatalogCache {
    pub fn new(ver: u64) -> Self {
        Self {
            schema_ver: AtomicU64::new(ver),
            inner: RwLock::new(DbCatalogCacheInner {
                schema_ver: ver,
                ..Default::default()
            }),
        }
    }

    #[inline]
    pub fn sync_ver(&self, ver: u64) {
        if self.schema_ver.load(Ordering::Acquire) != ver {
            let mut w = self.inner.write();
            if w.schema_ver != ver {
                w.clear(ver);
                self.schema_ver.store(ver, Ordering::Release);
            }
        }
    }

    pub fn clear(&self, ver: u64) {
        let mut w = self.inner.write();
        w.clear(ver);
        self.schema_ver.store(ver, Ordering::Release);
    }
}

pub struct Instance {
    mode: StorageMode,
    /// Keeps in-memory SQLite databases alive for the lifetime of this `Instance`.
    mem_anchors: Mutex<HashMap<String, Connection>>,
    catalog_lock: Mutex<()>,
    initialized_dbs: Mutex<HashMap<String, u64>>,
    db_catalog_version: AtomicU64,
    db_schema_versions: RwLock<HashMap<String, Arc<AtomicU64>>>,
    db_catalog_caches: RwLock<HashMap<String, Arc<DbCatalogCache>>>,
    query_stores: RwLock<HashMap<String, Arc<DbQueryStore>>>,
    has_wal_archiver_flag: AtomicBool,
    has_replication_hook_flag: AtomicBool,
    sa_password: RwLock<Option<String>>,
    server_version: RwLock<SqlServerVersion>,
    storage_config: RwLock<StorageConfig>,
    file_io_policy: RwLock<FileIoPolicy>,
    sequences: SequenceRegistry,
    pub app_locks: Arc<AppLockRegistry>,
    pub broker: BrokerRegistry,
    pub write_coordinator: Arc<WriteCoordinator>,
    pub lock_manager: LockManager,
    pub snapshot_manager: SnapshotManager,
    wal_archiver: RwLock<Arc<WalArchiver>>,
    replication_hook: RwLock<Option<Arc<dyn ReplicationHook>>>,
    tde_master_key: RwLock<Option<String>>,
    restoring_dbs: RwLock<HashSet<String>>,
    log_backup_watermarks: RwLock<HashMap<String, u64>>,
    linked_server_client: RwLock<Option<Arc<dyn LinkedServerClient>>>,
    next_tx_id: AtomicI64,
    server_principals: Arc<RwLock<ServerPrincipalsSnapshot>>,
}

impl Instance {
    pub fn in_memory() -> Result<Arc<Self>, SqlError> {
        let tag = Uuid::new_v4().simple().to_string();
        let inst = Arc::new(Self {
            mode: StorageMode::Memory { instance_tag: tag },
            mem_anchors: Mutex::new(HashMap::new()),
            catalog_lock: Mutex::new(()),
            initialized_dbs: Mutex::new(HashMap::new()),
            db_catalog_version: AtomicU64::new(1),
            db_schema_versions: RwLock::new(HashMap::new()),
            db_catalog_caches: RwLock::new(HashMap::new()),
            query_stores: RwLock::new(HashMap::new()),
            has_wal_archiver_flag: AtomicBool::new(false),
            has_replication_hook_flag: AtomicBool::new(false),
            sa_password: RwLock::new(None),
            server_version: RwLock::new(SqlServerVersion::Sql2022),
            storage_config: RwLock::new(StorageConfig::default()),
            file_io_policy: RwLock::new(FileIoPolicy::default()),
            sequences: Arc::new(Mutex::new(HashMap::new())),
            app_locks: Arc::new(AppLockRegistry::new()),
            broker: BrokerRegistry::new(),
            write_coordinator: Arc::new(WriteCoordinator::new()),
            lock_manager: LockManager::new(),
            snapshot_manager: SnapshotManager::new(),
            wal_archiver: RwLock::new(Arc::new(WalArchiver::new(None)?)),
            replication_hook: RwLock::new(None),
            tde_master_key: RwLock::new(None),
            restoring_dbs: RwLock::new(HashSet::new()),
            log_backup_watermarks: RwLock::new(HashMap::new()),
            linked_server_client: RwLock::new(None),
            next_tx_id: AtomicI64::new(100),
            server_principals: Arc::new(RwLock::new(ServerPrincipalsSnapshot::default())),
        });
        inst.bootstrap()?;
        inst.refresh_principals_cache();
        Ok(inst)
    }

    pub fn open_dir(dir: impl AsRef<Path>) -> Result<Arc<Self>, SqlError> {
        let path = dir.as_ref().to_path_buf();
        fs::create_dir_all(&path)
            .map_err(|e| SqlError::internal(format!("Cannot create data directory: {e}")))?;
        let inst = Arc::new(Self {
            mode: StorageMode::Directory(path),
            mem_anchors: Mutex::new(HashMap::new()),
            catalog_lock: Mutex::new(()),
            initialized_dbs: Mutex::new(HashMap::new()),
            db_catalog_version: AtomicU64::new(1),
            db_schema_versions: RwLock::new(HashMap::new()),
            db_catalog_caches: RwLock::new(HashMap::new()),
            query_stores: RwLock::new(HashMap::new()),
            has_wal_archiver_flag: AtomicBool::new(false),
            has_replication_hook_flag: AtomicBool::new(false),
            sa_password: RwLock::new(None),
            server_version: RwLock::new(SqlServerVersion::Sql2022),
            storage_config: RwLock::new(StorageConfig::default()),
            file_io_policy: RwLock::new(FileIoPolicy::default()),
            sequences: Arc::new(Mutex::new(HashMap::new())),
            app_locks: Arc::new(AppLockRegistry::new()),
            broker: BrokerRegistry::new(),
            write_coordinator: Arc::new(WriteCoordinator::new()),
            lock_manager: LockManager::new(),
            snapshot_manager: SnapshotManager::new(),
            wal_archiver: RwLock::new(Arc::new(WalArchiver::new(None)?)),
            replication_hook: RwLock::new(None),
            tde_master_key: RwLock::new(None),
            restoring_dbs: RwLock::new(HashSet::new()),
            log_backup_watermarks: RwLock::new(HashMap::new()),
            linked_server_client: RwLock::new(None),
            next_tx_id: AtomicI64::new(100),
            server_principals: Arc::new(RwLock::new(ServerPrincipalsSnapshot::default())),
        });
        inst.bootstrap()?;
        inst.refresh_principals_cache();
        inst.sync_tde_vfs_registry();
        Ok(inst)
    }

    pub fn set_tde_master_key(&self, key: Option<String>) {
        *self.tde_master_key.write() = key.filter(|s| !s.is_empty());
        self.sync_tde_vfs_registry();
    }

    pub fn sync_tde_vfs_registry(&self) {
        let StorageMode::Directory(dir) = &self.mode else {
            return;
        };
        let key_opt = self.tde_master_key().map(|mk| crate::tde::derive_key_256(&mk));
        let dummy_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", dummy_rt) else {
            return;
        };
        let Ok(mut stmt) =
            master.prepare("SELECT name FROM __master_databases WHERE COALESCE(is_tde_encrypted, 0) = 1")
        else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
            return;
        };
        if key_opt.is_some() {
            crate::aes_vfs::ensure_aes_vfs_registered();
        }
        for name in rows.flatten() {
            let safe = sanitize_db_filename(&name.to_ascii_lowercase());
            let main_path = dir.join(format!("{safe}.db"));
            if let Some(aes_key) = key_opt {
                crate::aes_vfs::register_encrypted_db_path(&main_path, aes_key);
            } else {
                crate::aes_vfs::unregister_encrypted_db_path(&main_path);
            }
            if let Ok(entries) = fs::read_dir(dir) {
                let fg_prefix = format!("{safe}__fg_");
                for entry in entries.flatten() {
                    if let Some(fname) = entry.file_name().to_str()
                        && fname.starts_with(&fg_prefix)
                        && fname.ends_with(".db")
                    {
                        if let Some(aes_key) = key_opt {
                            crate::aes_vfs::register_encrypted_db_path(&entry.path(), aes_key);
                        } else {
                            crate::aes_vfs::unregister_encrypted_db_path(&entry.path());
                        }
                    }
                }
            }
        }
    }

    fn is_user_db_marked_tde(&self, db_name: &str) -> Result<bool, SqlError> {
        if matches!(
            db_name.to_ascii_lowercase().as_str(),
            "master" | "tempdb" | "model" | "msdb"
        ) {
            return Ok(false);
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let flag: Option<i64> = master
            .query_row(
                "SELECT COALESCE(is_tde_encrypted, 0) FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![db_name],
                |r| r.get(0),
            )
            .ok();
        Ok(flag == Some(1))
    }

    pub fn set_live_database_encryption(&self, db_name: &str, enabled: bool) -> Result<(), SqlError> {
        let canonical = self
            .resolve_database_name(db_name)?
            .ok_or_else(|| SqlError::database_not_found(db_name))?;
        let StorageMode::Directory(dir) = &self.mode else {
            return Ok(());
        };
        let mk = self.tde_master_key().ok_or_else(|| {
            SqlError::new(
                33111,
                16,
                1,
                "TDE database encryption is ON, but no --tde-master-key is configured on server.",
            )
        })?;
        let cur_enabled = self.is_user_db_marked_tde(&canonical)?;
        if cur_enabled == enabled {
            return Ok(());
        }

        let key_bytes = crate::tde::derive_key_256(&mk);
        self.write_coordinator.close_db(&canonical);
        let _guard = self.catalog_lock.lock();

        let safe = sanitize_db_filename(&canonical.to_ascii_lowercase());
        let mut db_files = vec![dir.join(format!("{safe}.db"))];
        if let Ok(entries) = fs::read_dir(dir) {
            let fg_prefix = format!("{safe}__fg_");
            for entry in entries.flatten() {
                if let Some(fname) = entry.file_name().to_str()
                    && fname.starts_with(&fg_prefix)
                    && fname.ends_with(".db")
                {
                    db_files.push(entry.path());
                }
            }
        }

        crate::aes_vfs::ensure_aes_vfs_registered();
        let rw_create = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
        for p in &db_files {
            if !p.exists() {
                continue;
            }
            // Checkpoint and flush WAL using the file's *current* VFS before transforming bytes on disk.
            {
                let cur_conn = if cur_enabled && crate::aes_vfs::is_registered_encrypted_path(p) {
                    Connection::open_with_flags_and_vfs(p, rw_create, crate::aes_vfs::AES_VFS_NAME)
                } else {
                    Connection::open(p)
                }
                .map_err(|e| SqlError::internal(format!("TDE flush open failed: {e}")))?;
                cur_conn
                    .busy_timeout(Duration::from_millis(15000))
                    .map_err(|e| SqlError::internal(format!("TDE busy_timeout failed: {e}")))?;
                let cp_busy: i64 = cur_conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
                    .map_err(|e| SqlError::internal(format!("TDE wal_checkpoint failed: {e}")))?;
                if cp_busy != 0 {
                    return Err(SqlError::internal(format!(
                        "TDE wal_checkpoint returned busy={cp_busy} for '{}'",
                        p.display()
                    )));
                }
                let jm: String = cur_conn
                    .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                    .map_err(|e| SqlError::internal(format!("TDE journal_mode=DELETE failed: {e}")))?;
                let _ = jm;
            }
            for ext in ["-wal", "-shm", "-journal"] {
                if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                    let aux = p.with_file_name(format!("{fname}{ext}"));
                    remove_file_retry(&aux);
                }
            }
            crate::aes_vfs::transform_file_ctr(p, &key_bytes, "db")?;
            if enabled {
                crate::aes_vfs::register_encrypted_db_path(p, key_bytes);
            } else {
                crate::aes_vfs::unregister_encrypted_db_path(p);
            }
            {
                let new_conn = if enabled {
                    Connection::open_with_flags_and_vfs(p, rw_create, crate::aes_vfs::AES_VFS_NAME)
                } else {
                    Connection::open(p)
                }
                .map_err(|e| SqlError::internal(format!("TDE reopen failed: {e}")))?;
                new_conn
                    .execute_batch("PRAGMA journal_mode = WAL;")
                    .map_err(|e| SqlError::internal(format!("TDE WAL restore failed: {e}")))?;
            }
        }

        let master = self.open_raw_db(
            "master",
            Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa"))),
        )?;
        master
            .execute(
                "UPDATE __master_databases SET is_tde_encrypted = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![if enabled { 1i64 } else { 0i64 }, canonical],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        self.bump_db_schema_version(&canonical);
        Ok(())
    }

    pub fn db_schema_version_handle(&self, db_name: &str) -> Arc<AtomicU64> {
        let key = db_name.to_ascii_lowercase();
        if let Some(h) = self.db_schema_versions.read().get(&key) {
            return Arc::clone(h);
        }
        let mut guard = self.db_schema_versions.write();
        Arc::clone(
            guard
                .entry(key)
                .or_insert_with(|| Arc::new(AtomicU64::new(1))),
        )
    }

    pub fn bump_db_schema_version(&self, db_name: &str) {
        let h = self.db_schema_version_handle(db_name);
        h.fetch_add(1, Ordering::Release);
    }

    pub fn db_catalog_cache(&self, db_name: &str) -> Arc<DbCatalogCache> {
        let key = db_name.to_ascii_lowercase();
        if let Some(c) = self.db_catalog_caches.read().get(&key) {
            return Arc::clone(c);
        }
        let ver = self.db_schema_version_handle(db_name).load(Ordering::Acquire);
        let mut guard = self.db_catalog_caches.write();
        Arc::clone(
            guard
                .entry(key)
                .or_insert_with(|| Arc::new(DbCatalogCache::new(ver))),
        )
    }

    pub fn query_store_handle(&self, db_name: &str) -> Arc<DbQueryStore> {
        let key = db_name.to_ascii_lowercase();
        if let Some(s) = self.query_stores.read().get(&key) {
            return Arc::clone(s);
        }
        let mut guard = self.query_stores.write();
        Arc::clone(
            guard
                .entry(key)
                .or_insert_with(|| Arc::new(DbQueryStore::default())),
        )
    }

    pub fn record_query_store_fast(
        &self,
        db_name: &str,
        sql: &str,
        elapsed_us: u64,
        now_epoch_ms: u64,
    ) {
        let store = self.query_store_handle(db_name);
        store.record_fast(sql, elapsed_us, now_epoch_ms);
    }

    pub fn take_dirty_query_store_entries(
        &self,
        db_name: &str,
    ) -> Vec<(String, u64, u64, u64, u64)> {
        let key = db_name.to_ascii_lowercase();
        let Some(store) = self.query_stores.read().get(&key).cloned() else {
            return Vec::new();
        };
        if !store.has_dirty.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        let mut out = Vec::new();
        let entries = store.entries.read();
        for (sql, entry) in entries.iter() {
            if entry.dirty.swap(false, Ordering::AcqRel) {
                out.push((
                    sql.clone(),
                    entry.count_executions.load(Ordering::Relaxed),
                    entry.total_duration_us.load(Ordering::Relaxed),
                    entry.last_duration_us.load(Ordering::Relaxed),
                    entry.last_exec_epoch_ms.load(Ordering::Relaxed),
                ));
            }
        }
        out
    }

    pub fn clear_query_store(&self, db_name: &str) {
        let key = db_name.to_ascii_lowercase();
        self.query_stores.write().remove(&key);
    }

    pub fn tde_master_key(&self) -> Option<String> {
        self.tde_master_key.read().clone()
    }

    pub fn set_wal_archive_dir(&self, dir: Option<PathBuf>) -> Result<(), SqlError> {
        let archiver = Arc::new(WalArchiver::new(dir)?);
        self.has_wal_archiver_flag
            .store(archiver.is_enabled(), Ordering::Release);
        *self.wal_archiver.write() = archiver;
        Ok(())
    }

    #[inline]
    pub fn has_wal_archiver(&self) -> bool {
        self.has_wal_archiver_flag.load(Ordering::Relaxed)
    }

    pub fn wal_archiver(&self) -> Arc<WalArchiver> {
        Arc::clone(&self.wal_archiver.read())
    }

    pub fn set_replication_hook(&self, hook: Option<Arc<dyn ReplicationHook>>) {
        self.has_replication_hook_flag
            .store(hook.is_some(), Ordering::Release);
        *self.replication_hook.write() = hook;
    }

    #[inline]
    pub fn has_replication_hook(&self) -> bool {
        self.has_replication_hook_flag.load(Ordering::Relaxed)
    }

    pub fn replication_hook(&self) -> Option<Arc<dyn ReplicationHook>> {
        self.replication_hook.read().clone()
    }

    pub fn set_sa_password(&self, password: Option<String>) {
        let hashed = password.map(|pw| hash_password_argon2(&pw).unwrap_or(pw));
        *self.sa_password.write() = hashed;
    }

    pub fn set_storage_config(&self, cfg: StorageConfig) {
        self.write_coordinator.set_window_us(cfg.group_commit_window_us);
        *self.storage_config.write() = cfg;
    }

    pub fn storage_config(&self) -> StorageConfig {
        *self.storage_config.read()
    }

    pub fn set_file_io_policy(&self, policy: FileIoPolicy) {
        *self.file_io_policy.write() = policy;
    }

    pub fn file_io_policy(&self) -> FileIoPolicy {
        self.file_io_policy.read().clone()
    }

    pub fn resolve_bulk_path(&self, raw_path: &str) -> Result<PathBuf, SqlError> {
        let policy = self.file_io_policy.read().clone();
        resolve_sandboxed_path(policy.bulk_dir.as_deref(), raw_path, policy.allow_file_io, false)
    }

    pub fn sql_version(&self) -> SqlServerVersion {
        *self.server_version.read()
    }

    pub fn set_sql_version(&self, version: SqlServerVersion) {
        *self.server_version.write() = version;
        let def_compat = version.default_compat_level();
        if let Ok(master) = self.open_raw_db("master", Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")))) {
            let _ = master.execute(
                "UPDATE __master_databases SET compatibility_level = ?1 WHERE name IN ('master', 'tempdb', 'model', 'msdb')",
                params![def_compat],
            );
            if let Ok(dbs) = self.list_databases_from(&master) {
                let _ = sync_databases_cache(&master, &dbs);
            }
            let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
            self.initialized_dbs.lock().insert("master".to_string(), ver);
        }
    }

    fn bootstrap(&self) -> Result<(), SqlError> {
        let _guard = self.catalog_lock.lock();
        let dummy_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", dummy_rt)?;
        if matches!(self.mode, StorageMode::Directory(_)) {
            master
                .execute_batch("PRAGMA journal_mode = WAL;")
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        master
            .execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS __master_databases (
                    database_id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
                    create_date TEXT NOT NULL,
                    compatibility_level INTEGER NOT NULL DEFAULT 160
                );
                CREATE TABLE IF NOT EXISTS __master_logins (
                    name TEXT PRIMARY KEY COLLATE SQL_Latin1_General_CP1_CI_AS,
                    password TEXT NOT NULL,
                    create_date TEXT NOT NULL,
                    default_database TEXT NOT NULL DEFAULT 'master'
                );
                CREATE TABLE IF NOT EXISTS __master_linked_servers (
                    server_id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
                    product TEXT NOT NULL DEFAULT '',
                    provider TEXT NOT NULL DEFAULT 'SQLNCLI',
                    data_source TEXT NOT NULL DEFAULT '',
                    catalog TEXT NULL,
                    rmt_user TEXT NULL,
                    rmt_password TEXT NULL
                );
                CREATE TABLE IF NOT EXISTS __master_server_roles (
                    principal_id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
                    is_fixed_role INTEGER NOT NULL DEFAULT 0,
                    owning_principal_id INTEGER NOT NULL DEFAULT 1,
                    create_date TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS __master_server_role_members (
                    role_principal_id INTEGER NOT NULL,
                    member_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
                    PRIMARY KEY (role_principal_id, member_name)
                );
                CREATE TABLE IF NOT EXISTS __master_messages (
                    message_id INTEGER PRIMARY KEY,
                    language_id INTEGER NOT NULL DEFAULT 1033,
                    severity INTEGER NOT NULL DEFAULT 16,
                    is_event_logged INTEGER NOT NULL DEFAULT 0,
                    text TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS __master_configurations (
                    configuration_id INTEGER PRIMARY KEY,
                    name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
                    value INTEGER NOT NULL,
                    minimum INTEGER NOT NULL,
                    maximum INTEGER NOT NULL,
                    value_in_use INTEGER NOT NULL,
                    description TEXT NOT NULL,
                    is_dynamic INTEGER NOT NULL DEFAULT 1,
                    is_advanced INTEGER NOT NULL DEFAULT 0
                );
                "#,
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;

        let _ = master.execute(
            "ALTER TABLE __master_databases ADD COLUMN compatibility_level INTEGER NOT NULL DEFAULT 160",
            [],
        );
        let _ = master.execute(
            "ALTER TABLE __master_databases ADD COLUMN is_tde_encrypted INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = master.execute(
            "ALTER TABLE __master_logins ADD COLUMN default_database TEXT NOT NULL DEFAULT 'master'",
            [],
        );
        let _ = master.execute(
            "ALTER TABLE __master_logins ADD COLUMN is_disabled INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = master.execute(
            "ALTER TABLE __master_databases ADD COLUMN owner_name TEXT NOT NULL DEFAULT 'sa'",
            [],
        );
        let _ = master.execute(
            "ALTER TABLE __master_linked_servers ADD COLUMN options_json TEXT NOT NULL DEFAULT '{}'",
            [],
        );
        let def_compat = self.sql_version().default_compat_level();
        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        for sys_db in ["master", "tempdb", "model", "msdb"] {
            master
                .execute(
                    "INSERT OR IGNORE INTO __master_databases (name, create_date, compatibility_level) VALUES (?1, ?2, ?3)",
                    params![sys_db, now, def_compat],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        let fixed_srv_roles: &[(i64, &str)] = &[
            (2, "public"),
            (3, "sysadmin"),
            (4, "securityadmin"),
            (5, "serveradmin"),
            (6, "setupadmin"),
            (7, "processadmin"),
            (8, "diskadmin"),
            (9, "dbcreator"),
            (10, "bulkadmin"),
        ];
        for (pid, rname) in fixed_srv_roles {
            master
                .execute(
                    "INSERT OR IGNORE INTO __master_server_roles (principal_id, name, is_fixed_role, owning_principal_id, create_date) VALUES (?1, ?2, 1, 1, ?3)",
                    params![pid, rname, now],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        master
            .execute(
                "INSERT OR IGNORE INTO __master_server_role_members (role_principal_id, member_name) VALUES (3, 'sa')",
                [],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        type DefaultCfgSeed<'a> = (i32, &'a str, i32, i32, i32, &'a str, i32, i32);
        let default_cfgs: &[DefaultCfgSeed<'_>] = &[
            (518, "show advanced options", 0, 0, 1, "show advanced options", 1, 0),
            (1544, "max server memory (MB)", 2147483647, 128, 2147483647, "Maximum size of server memory (MB)", 1, 1),
            (1539, "max degree of parallelism", 0, 0, 32767, "maximum degree of parallelism", 1, 1),
            (1538, "cost threshold for parallelism", 5, 0, 32767, "cost threshold for parallelism", 1, 1),
            (109, "fill factor (%)", 0, 0, 100, "Default fill factor percentage", 0, 1),
            (124, "default language", 0, 0, 9999, "default language", 1, 0),
            (115, "nested triggers", 1, 0, 1, "Allow triggers to be invoked by other triggers", 1, 0),
            (1562, "clr enabled", 0, 0, 1, "CLR user code execution enabled in the server", 1, 0),
            (16391, "contained database authentication", 0, 0, 1, "Enables contained databases", 1, 0),
            (1576, "remote admin connections", 0, 0, 1, "Dedicated Admin Connections are allowed from remote clients", 1, 0),
        ];
        for (cid, cname, val, min_v, max_v, desc, is_dyn, is_adv) in default_cfgs {
            master
                .execute(
                    "INSERT OR IGNORE INTO __master_configurations (configuration_id, name, value, minimum, maximum, value_in_use, description, is_dynamic, is_advanced) VALUES (?1, ?2, ?3, ?4, ?5, ?3, ?6, ?7, ?8)",
                    params![cid, cname, val, min_v, max_v, desc, is_dyn, is_adv],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }

        // Ensure master's own catalog tables exist
        initialize_db_catalog(&master)?;
        let dbs = self.list_databases_from(&master)?;
        sync_databases_cache(&master, &dbs)?;
        let ver = self.db_catalog_version.load(Ordering::Acquire);
        self.initialized_dbs.lock().insert("master".to_string(), ver);

        // Bootstrap msdb database with SQL Agent system tables
        let msdb_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("msdb", "sa")));
        let msdb = self.open_raw_db("msdb", msdb_rt)?;
        if matches!(self.mode, StorageMode::Directory(_)) {
            let _ = msdb.execute_batch("PRAGMA journal_mode = WAL;");
        }
        initialize_db_catalog(&msdb)?;
        sync_databases_cache(&msdb, &dbs)?;
        initialize_msdb_agent_tables(&msdb)?;
        self.initialized_dbs.lock().insert("msdb".to_string(), ver);
        Ok(())
    }

    fn open_raw_db(
        &self,
        db_name: &str,
        runtime: Arc<RwLock<SessionRuntimeInfo>>,
    ) -> Result<Connection, SqlError> {
        let key = db_name.to_ascii_lowercase();
        let conn = match &self.mode {
            StorageMode::Memory { instance_tag } => {
                let uri = memory_db_uri(instance_tag, &key);
                let mut anchors = self.mem_anchors.lock();
                if !anchors.contains_key(&key) {
                    let anchor = Connection::open_with_flags(
                        &uri,
                        OpenFlags::SQLITE_OPEN_READ_WRITE
                            | OpenFlags::SQLITE_OPEN_CREATE
                            | OpenFlags::SQLITE_OPEN_URI,
                    )
                    .map_err(|e| SqlError::internal(format!("Failed to open memory db '{db_name}': {e}")))?;
                    let anchor_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(db_name, "sa")));
                    register_sqlite_extensions(&anchor, anchor_rt)
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    anchor
                        .execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 15000;")
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    anchors.insert(key.clone(), anchor);
                }
                Connection::open_with_flags(
                    &uri,
                    OpenFlags::SQLITE_OPEN_READ_WRITE
                        | OpenFlags::SQLITE_OPEN_CREATE
                        | OpenFlags::SQLITE_OPEN_URI,
                )
                .map_err(|e| SqlError::internal(format!("Failed to open memory db '{db_name}': {e}")))?
            }
            StorageMode::Directory(dir) => {
                let safe = sanitize_db_filename(&key);
                let path = dir.join(format!("{safe}.db"));
                let mut use_aes = crate::aes_vfs::is_registered_encrypted_path(&path);
                if !use_aes && self.is_user_db_marked_tde(db_name)? {
                    if let Some(mk) = self.tde_master_key() {
                        let aes_key = crate::tde::derive_key_256(&mk);
                        crate::aes_vfs::ensure_aes_vfs_registered();
                        crate::aes_vfs::register_encrypted_db_path(&path, aes_key);
                        use_aes = true;
                    } else {
                        return Err(SqlError::new(
                            33111,
                            16,
                            1,
                            "Cannot find server certificate or master key to open TDE encrypted database.",
                        ));
                    }
                }
                let c = if use_aes {
                    crate::aes_vfs::ensure_aes_vfs_registered();
                    Connection::open_with_flags_and_vfs(
                        &path,
                        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
                        crate::aes_vfs::AES_VFS_NAME,
                    )
                } else {
                    Connection::open(&path)
                }
                .map_err(|e| SqlError::internal(format!("Failed to open db '{db_name}': {e}")))?;
                let sc = *self.storage_config.read();
                let sync_kw = match sc.synchronous {
                    SyncMode::Full => "FULL",
                    SyncMode::Normal => "NORMAL",
                };
                let mmap_pragma = if use_aes {
                    ""
                } else {
                    " PRAGMA mmap_size = 268435456;"
                };
                let pragmas = format!(
                    "PRAGMA synchronous = {sync_kw}; PRAGMA cache_size = {}; PRAGMA wal_autocheckpoint = {}; PRAGMA temp_store = MEMORY;{mmap_pragma}",
                    sc.cache_size_kb, sc.wal_autocheckpoint
                );
                c.execute_batch(&pragmas)
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                c
            }
        };

        conn.set_prepared_statement_cache_capacity(64);

        register_sqlite_extensions(&conn, Arc::clone(&runtime))
            .map_err(|e| SqlError::internal(format!("Failed to register SQLite extensions: {e}")))?;
        {
            let seqs = Arc::clone(&self.sequences);
            let rt_seq = runtime;
            conn.create_scalar_function(
                "tsql_next_seq",
                2,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                move |ctx| {
                    let schema: String = ctx.get(0)?;
                    let name: String = ctx.get(1)?;
                    let db = rt_seq.read().db_name.to_ascii_lowercase();
                    let key = (db, schema.to_ascii_lowercase(), name.to_ascii_lowercase());
                    let mut guard = seqs.lock();
                    let Some(st) = guard.get_mut(&key) else {
                        return Err(rusqlite::Error::UserFunctionError(
                            format!("Invalid sequence object name '{schema}.{name}'.").into(),
                        ));
                    };
                    st.next_val().map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
                },
            )
            .map_err(|e| SqlError::internal(format!("Failed to register tsql_next_seq: {e}")))?;
        }
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 15000;")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(conn)
    }

    fn list_databases_from(&self, master: &Connection) -> Result<Vec<(i64, String, String, i32)>, SqlError> {
        let mut stmt = master
            .prepare("SELECT database_id, name, create_date, compatibility_level FROM __master_databases ORDER BY database_id ASC")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| SqlError::internal(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn list_databases(&self) -> Result<Vec<(i64, String, String, i32)>, SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        self.list_databases_from(&master)
    }

    pub fn resolve_database_name(&self, name: &str) -> Result<Option<String>, SqlError> {
        let dbs = self.list_databases()?;
        Ok(dbs
            .into_iter()
            .find(|(_, n, _, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, n, _, _)| n))
    }

    pub fn get_database_compat_level(&self, name: &str) -> Result<i32, SqlError> {
        let dbs = self.list_databases()?;
        dbs.into_iter()
            .find(|(_, n, _, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, _, _, c)| c)
            .ok_or_else(|| SqlError::database_not_found(name))
    }

    pub fn set_database_compat_level(&self, name: &str, level: i32) -> Result<(), SqlError> {
        if !matches!(level, 100 | 110 | 120 | 130 | 140 | 150 | 160 | 170) {
            return Err(SqlError::new(
                15048,
                16,
                1,
                "Valid values of the database compatibility level are 100, 110, 120, 130, 140, 150, 160, or 170.",
            ));
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let updated = master
            .execute(
                "UPDATE __master_databases SET compatibility_level = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![level, name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if updated == 0 {
            return Err(SqlError::database_not_found(name));
        }
        let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
        let dbs = self.list_databases_from(&master)?;
        sync_databases_cache(&master, &dbs)?;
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
        self.snapshot_manager
            .set_db_flags(&canonical, allow_snapshot, rcsi);
        Ok(())
    }

    pub fn create_database(&self, name: &str) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let existing: Option<String> = master
            .query_row(
                "SELECT name FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .ok();
        if existing.is_some() {
            return Err(SqlError::database_already_exists(name));
        }

        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        let def_compat = self.sql_version().default_compat_level();
        master
            .execute(
                "INSERT INTO __master_databases (name, create_date, compatibility_level) VALUES (?1, ?2, ?3)",
                params![name, now, def_compat],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;

        // Initialize the new database's catalog
        let _guard = self.catalog_lock.lock();
        let db_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(name, "sa")));
        let conn = self.open_raw_db(name, db_rt)?;
        if matches!(self.mode, StorageMode::Directory(_)) {
            conn.execute_batch("PRAGMA journal_mode = WAL;")
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        initialize_db_catalog(&conn)?;
        let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
        let dbs = self.list_databases_from(&master)?;
        sync_databases_cache(&conn, &dbs)?;
        sync_databases_cache(&master, &dbs)?;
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
            return Err(SqlError::internal(format!(
                "Cannot drop system database '{name}'."
            )));
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let deleted = master
            .execute(
                "DELETE FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;

        if deleted == 0 {
            if if_exists {
                return Ok(());
            }
            return Err(SqlError::database_not_found(name));
        }

        let key = name.to_ascii_lowercase();
        self.write_coordinator.close_db(name);
        self.clear_query_store(name);
        self.db_catalog_caches.write().remove(&key);
        self.db_schema_versions.write().remove(&key);
        self.bump_db_schema_version(name);
        let _guard = self.catalog_lock.lock();
        self.initialized_dbs.lock().remove(&key);
        match &self.mode {
            StorageMode::Memory { .. } => {
                self.mem_anchors.lock().remove(&key);
            }
            StorageMode::Directory(dir) => {
                let safe = sanitize_db_filename(&key);
                for ext in ["db", "db-wal", "db-shm"] {
                    let p = dir.join(format!("{safe}.{ext}"));
                    if ext == "db" {
                        crate::aes_vfs::unregister_encrypted_db_path(&p);
                    }
                    remove_file_retry(&p);
                }
                if let Ok(entries) = fs::read_dir(dir) {
                    let fg_prefix = format!("{safe}__fg_");
                    for entry in entries.flatten() {
                        if let Some(fname) = entry.file_name().to_str()
                            && fname.starts_with(&fg_prefix)
                        {
                            crate::aes_vfs::unregister_encrypted_db_path(&entry.path());
                            remove_file_retry(&entry.path());
                        }
                    }
                }
            }
        }
        let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
        let dbs = self.list_databases_from(&master)?;
        sync_databases_cache(&master, &dbs)?;
        self.initialized_dbs.lock().insert("master".to_string(), ver);
        self.bump_db_schema_version(name);
        Ok(())
    }

    pub fn set_database_owner(&self, db_name: &str, owner: &str) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let changed = master
            .execute(
                "UPDATE __master_databases SET owner_name = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![owner, db_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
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
            return Err(SqlError::syntax("Invalid new database name.", 1));
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let exists_old: Option<String> = master
            .query_row(
                "SELECT name FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![old_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let Some(canonical_old) = exists_old else {
            return Err(SqlError::database_not_found(old_name));
        };
        let exists_new: Option<String> = master
            .query_row(
                "SELECT name FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![new_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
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
        self.write_coordinator.close_db(&canonical_old);
        self.clear_query_store(&canonical_old);
        self.db_catalog_caches.write().remove(&old_key);
        self.db_schema_versions.write().remove(&old_key);
        let _guard = self.catalog_lock.lock();
        self.initialized_dbs.lock().remove(&old_key);

        match &self.mode {
            StorageMode::Memory { .. } => {
                let mut anchors = self.mem_anchors.lock();
                if let Some(conn) = anchors.remove(&old_key) {
                    anchors.insert(new_key, conn);
                }
            }
            StorageMode::Directory(dir) => {
                let old_safe = sanitize_db_filename(&old_key);
                let new_safe = sanitize_db_filename(&new_key);
                for ext in ["db", "db-wal", "db-shm"] {
                    let src = dir.join(format!("{old_safe}.{ext}"));
                    let dst = dir.join(format!("{new_safe}.{ext}"));
                    if src.exists() {
                        let _ = fs::rename(&src, &dst);
                    }
                }
            }
        }

        master
            .execute(
                "UPDATE __master_databases SET name = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![new_name, canonical_old],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let dbs = self.list_databases_from(&master)?;
        sync_databases_cache(&master, &dbs)?;
        self.db_catalog_version.fetch_add(1, Ordering::Release);
        self.bump_db_schema_version(new_name);
        Ok(())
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
                conn.execute_batch("PRAGMA journal_mode = WAL;")
                    .map_err(|e| SqlError::internal(e.to_string()))?;
            }
            initialize_db_catalog(conn)?;
            if let Ok(mut stmt) = conn.prepare(
                "SELECT s.name, q.name, q.current_value, q.increment_by, q.min_value, q.max_value, q.is_cycling, q.has_started FROM __sys_sequences q JOIN __sys_schemas s ON s.schema_id = q.schema_id",
            ) && let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    SequenceState {
                        current: r.get(2)?,
                        increment: r.get(3)?,
                        min_val: r.get::<_, Option<i64>>(4)?.unwrap_or(i64::MIN),
                        max_val: r.get::<_, Option<i64>>(5)?.unwrap_or(i64::MAX),
                        cycle: r.get::<_, i64>(6)? != 0,
                        started: r.get::<_, i64>(7)? != 0,
                    },
                ))
            }) {
                let mut guard = self.sequences.lock();
                for (sname, qname, st) in rows.flatten() {
                    guard.insert(
                        (
                            key.clone(),
                            sname.to_ascii_lowercase(),
                            qname.to_ascii_lowercase(),
                        ),
                        st,
                    );
                }
            }
        }
        let dbs = self.list_databases()?;
        sync_databases_cache(conn, &dbs)?;
        sync_server_principals_cache(conn, &self.server_principal_rows())?;
        self.initialized_dbs.lock().insert(key, target_ver);
        Ok(())
    }

    pub fn db_catalog_version(&self) -> u64 {
        self.db_catalog_version.load(Ordering::Acquire)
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

    pub fn is_database_restoring(&self, db_name: &str) -> bool {
        self.restoring_dbs
            .read()
            .contains(&db_name.to_ascii_lowercase())
    }

    pub fn set_database_restoring(&self, db_name: &str, restoring: bool) {
        let key = db_name.to_ascii_lowercase();
        let mut guard = self.restoring_dbs.write();
        if restoring {
            guard.insert(key);
        } else {
            guard.remove(&key);
        }
    }

    pub fn open_database_connection(
        &self,
        db_name: &str,
        runtime: Arc<RwLock<SessionRuntimeInfo>>,
    ) -> Result<(String, Connection), SqlError> {
        self.open_database_connection_inner(db_name, runtime, false)
    }

    pub fn open_database_connection_bypass_restoring(
        &self,
        db_name: &str,
        runtime: Arc<RwLock<SessionRuntimeInfo>>,
    ) -> Result<(String, Connection), SqlError> {
        self.open_database_connection_inner(db_name, runtime, true)
    }

    fn open_database_connection_inner(
        &self,
        db_name: &str,
        runtime: Arc<RwLock<SessionRuntimeInfo>>,
        bypass_restoring: bool,
    ) -> Result<(String, Connection), SqlError> {
        let dbs = self.list_databases()?;
        let (_, canonical, _, compat) = dbs
            .into_iter()
            .find(|(_, n, _, _)| n.eq_ignore_ascii_case(db_name))
            .ok_or_else(|| SqlError::database_not_found(db_name))?;
        if !bypass_restoring && self.is_database_restoring(&canonical) {
            return Err(SqlError::new(
                927,
                14,
                2,
                format!("Database '{canonical}' cannot be opened. It is in the middle of a restore."),
            ));
        }
        {
            let mut rt_w = runtime.write();
            rt_w.db_name = canonical.clone();
            rt_w.server_version = self.sql_version();
            rt_w.compat_level = compat;
        }
        let conn = self.open_raw_db(&canonical, runtime)?;
        self.ensure_db_initialized(&canonical, &conn)?;
        self.attach_existing_filegroups(&canonical, &conn)?;
        let _ = self.sync_connection_servers_cache(&conn);
        Ok((canonical, conn))
    }

    pub fn set_linked_server_client(&self, client: Option<Arc<dyn LinkedServerClient>>) {
        *self.linked_server_client.write() = client;
    }

    pub fn linked_server_client(&self) -> Option<Arc<dyn LinkedServerClient>> {
        self.linked_server_client.read().clone()
    }

    pub fn add_linked_server(
        &self,
        name: &str,
        product: &str,
        provider: &str,
        data_source: &str,
        catalog: Option<&str>,
    ) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        master
            .execute(
                "INSERT OR REPLACE INTO __master_linked_servers (name, product, provider, data_source, catalog) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![name, product, provider, data_source, catalog],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn set_linked_server_login(
        &self,
        server_name: &str,
        rmt_user: Option<&str>,
        rmt_password: Option<&str>,
    ) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let changed = master
            .execute(
                "UPDATE __master_linked_servers SET rmt_user = ?1, rmt_password = ?2 WHERE name = ?3 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![rmt_user, rmt_password, server_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if changed == 0 {
            return Err(SqlError::new(
                15015,
                16,
                1,
                format!("The server '{server_name}' does not exist."),
            ));
        }
        Ok(())
    }

    pub fn drop_linked_server(&self, server_name: &str) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let changed = master
            .execute(
                "DELETE FROM __master_linked_servers WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![server_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if changed == 0 {
            return Err(SqlError::new(
                15015,
                16,
                1,
                format!("The server '{server_name}' does not exist."),
            ));
        }
        Ok(())
    }

    pub fn drop_linked_server_login(&self, server_name: &str) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let changed = master
            .execute(
                "UPDATE __master_linked_servers SET rmt_user = NULL, rmt_password = NULL WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![server_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if changed == 0 {
            return Err(SqlError::new(
                15015,
                16,
                1,
                format!("The server '{server_name}' does not exist."),
            ));
        }
        Ok(())
    }

    pub fn set_linked_server_option(
        &self,
        server_name: &str,
        opt_name: &str,
        opt_value: bool,
    ) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let cur_json: Option<String> = master
            .query_row(
                "SELECT COALESCE(options_json, '{}') FROM __master_linked_servers WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![server_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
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
        master
            .execute(
                "UPDATE __master_linked_servers SET options_json = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![next, server_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn get_linked_server(&self, server_name: &str) -> Result<Option<LinkedServerConfig>, SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        master
            .query_row(
                "SELECT server_id, name, product, provider, data_source, catalog, rmt_user, rmt_password FROM __master_linked_servers WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![server_name],
                |r| {
                    Ok(LinkedServerConfig {
                        server_id: r.get(0)?,
                        name: r.get(1)?,
                        product: r.get(2)?,
                        provider: r.get(3)?,
                        data_source: r.get(4)?,
                        catalog: r.get(5)?,
                        rmt_user: r.get(6)?,
                        rmt_password: r.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))
    }

    pub fn list_linked_servers(&self) -> Result<Vec<LinkedServerConfig>, SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let mut st = master
            .prepare("SELECT server_id, name, product, provider, data_source, catalog, rmt_user, rmt_password FROM __master_linked_servers ORDER BY server_id")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows = st.query([]).map_err(|e| SqlError::internal(e.to_string()))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().map_err(|e| SqlError::internal(e.to_string()))? {
            out.push(LinkedServerConfig {
                server_id: r.get(0).map_err(|e| SqlError::internal(e.to_string()))?,
                name: r.get(1).map_err(|e| SqlError::internal(e.to_string()))?,
                product: r.get(2).map_err(|e| SqlError::internal(e.to_string()))?,
                provider: r.get(3).map_err(|e| SqlError::internal(e.to_string()))?,
                data_source: r.get(4).map_err(|e| SqlError::internal(e.to_string()))?,
                catalog: r.get(5).map_err(|e| SqlError::internal(e.to_string()))?,
                rmt_user: r.get(6).map_err(|e| SqlError::internal(e.to_string()))?,
                rmt_password: r.get(7).map_err(|e| SqlError::internal(e.to_string()))?,
            });
        }
        Ok(out)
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
        let safe_db = sanitize_db_filename(&db_name.to_ascii_lowercase());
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

    fn attach_existing_filegroups(&self, db_name: &str, conn: &Connection) -> Result<(), SqlError> {
        if !matches!(self.mode, StorageMode::Directory(_)) {
            return Ok(());
        }
        let mut stmt = conn
            .prepare("SELECT DISTINCT filegroup FROM __sys_tables WHERE LOWER(filegroup) != 'primary'")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let fgs: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| SqlError::internal(e.to_string()))?
            .flatten()
            .collect();
        drop(stmt);
        for fg in fgs {
            self.ensure_filegroup_attached(db_name, conn, &fg)?;
        }
        Ok(())
    }

    pub fn db_attach_spec(&self, db_name: &str) -> Result<(String, String), SqlError> {
        let canonical = self
            .resolve_database_name(db_name)?
            .ok_or_else(|| SqlError::database_not_found(db_name))?;
        let key = canonical.to_ascii_lowercase();
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(canonical.clone(), "sa")));
        let conn = self.open_raw_db(&canonical, rt)?;
        self.ensure_db_initialized(&canonical, &conn)?;
        drop(conn);
        let dsn = match &self.mode {
            StorageMode::Memory { instance_tag } => memory_db_uri(instance_tag, &key),
            StorageMode::Directory(dir) => {
                let safe = sanitize_db_filename(&key);
                dir.join(format!("{safe}.db")).to_string_lossy().into_owned()
            }
        };
        Ok((canonical, dsn))
    }

    pub fn parallel_read_db_path(&self, db_name: &str) -> Option<PathBuf> {
        let StorageMode::Directory(dir) = &self.mode else {
            return None;
        };
        let key = db_name.to_ascii_lowercase();
        let safe = sanitize_db_filename(&key);
        let path = dir.join(format!("{safe}.db"));
        if crate::aes_vfs::is_registered_encrypted_path(&path) || !path.exists() {
            return None;
        }
        Some(path)
    }

    pub fn create_login(&self, name: &str, password: &str) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let existing: Option<String> = master
            .query_row(
                "SELECT name FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .ok();
        if existing.is_some() {
            return Err(SqlError::object_already_exists(name));
        }
        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        let hashed = hash_password_argon2(password)?;
        master
            .execute(
                "INSERT INTO __master_logins (name, password, create_date) VALUES (?1, ?2, ?3)",
                params![name, hashed, now],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn alter_login(
        &self,
        name: &str,
        password: Option<&str>,
        enable: Option<bool>,
        default_database: Option<&str>,
    ) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let existing: Option<String> = master
            .query_row(
                "SELECT name FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .ok();
        if existing.is_none() {
            return Err(SqlError::invalid_object(name));
        }
        if let Some(pw) = password {
            let hashed = hash_password_argon2(pw)?;
            master
                .execute(
                    "UPDATE __master_logins SET password = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![hashed, name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        if let Some(en) = enable {
            let dis: i64 = if en { 0 } else { 1 };
            master
                .execute(
                    "UPDATE __master_logins SET is_disabled = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![dis, name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        if let Some(ddb) = default_database {
            master
                .execute(
                    "UPDATE __master_logins SET default_database = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![ddb, name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    }

    pub fn login_exists(&self, name: &str) -> bool {
        if name.eq_ignore_ascii_case("sa") {
            return true;
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return false;
        };
        master
            .query_row(
                "SELECT 1 FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![name],
                |_| Ok(()),
            )
            .is_ok()
    }

    pub fn drop_login(&self, name: &str, if_exists: bool) -> Result<(), SqlError> {
        if name.eq_ignore_ascii_case("sa") {
            return Err(SqlError::internal("Cannot drop the 'sa' login."));
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let deleted = master
            .execute(
                "DELETE FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if deleted == 0 && !if_exists {
            return Err(SqlError::invalid_object(name));
        }
        Ok(())
    }

    pub fn shared_principals(&self) -> Arc<RwLock<ServerPrincipalsSnapshot>> {
        Arc::clone(&self.server_principals)
    }

    pub fn refresh_principals_cache(&self) {
        let (roles, memberships) = self.server_role_snapshot();
        let logins = self.login_snapshot();
        {
            let mut w = self.server_principals.write();
            w.roles = roles;
            w.memberships = memberships;
            w.logins = logins;
        }
        self.db_catalog_version.fetch_add(1, Ordering::AcqRel);
    }

    pub fn server_principal_rows(&self) -> Vec<(i64, String, i64, String, String)> {
        let mut out = vec![(
            1i64,
            "sa".to_string(),
            0i64,
            "master".to_string(),
            "2003-04-08 09:10:42.287".to_string(),
        )];
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return out;
        };
        if let Ok(mut stmt) = master.prepare(
            "SELECT rowid, name, COALESCE(is_disabled, 0), COALESCE(default_database, 'master'), COALESCE(create_date, '') FROM __master_logins ORDER BY rowid",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rid), Ok(name), Ok(dis), Ok(ddb), Ok(cd)) = (
                    r.get::<_, i64>(0),
                    r.get::<_, String>(1),
                    r.get::<_, i64>(2),
                    r.get::<_, String>(3),
                    r.get::<_, String>(4),
                ) {
                    if name.eq_ignore_ascii_case("sa") {
                        continue;
                    }
                    out.push((rid + 255, name, dis, ddb, cd));
                }
            }
        }
        out
    }

    pub fn allocate_tx_id(&self) -> i64 {
        self.next_tx_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn add_custom_message(
        &self,
        msgnum: i32,
        severity: i32,
        msgtext: &str,
        lang: i32,
        with_log: bool,
        replace: bool,
    ) -> Result<(), SqlError> {
        if msgnum <= 50000 {
            return Err(SqlError::new(
                15043,
                16,
                1,
                "You must specify a message number greater than 50000.",
            ));
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let exists: bool = master
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM __master_messages WHERE message_id = ?1)",
                params![msgnum],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if exists && !replace {
            return Err(SqlError::new(
                15041,
                16,
                1,
                format!("Message number {msgnum} already exists. Specify WITH REPLACE to overwrite it."),
            ));
        }
        master
            .execute(
                "INSERT OR REPLACE INTO __master_messages (message_id, language_id, severity, is_event_logged, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![msgnum, lang, severity, i32::from(with_log), msgtext],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn drop_custom_message(&self, msgnum: i32) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let deleted = master
            .execute(
                "DELETE FROM __master_messages WHERE message_id = ?1",
                params![msgnum],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if deleted == 0 {
            return Err(SqlError::new(
                15046,
                16,
                1,
                format!("Cannot drop message {msgnum} because it does not exist."),
            ));
        }
        Ok(())
    }

    pub fn lookup_custom_message(&self, msgnum: i32) -> Option<(i32, String)> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt).ok()?;
        master
            .query_row(
                "SELECT severity, text FROM __master_messages WHERE message_id = ?1 LIMIT 1",
                params![msgnum],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()
    }

    pub fn list_custom_messages(&self) -> Vec<(i32, i32, i32, bool, String)> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Ok(mut stmt) = master.prepare(
            "SELECT message_id, language_id, severity, is_event_logged, text FROM __master_messages ORDER BY message_id",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(id), Ok(l), Ok(s), Ok(log), Ok(txt)) = (
                    r.get(0),
                    r.get(1),
                    r.get(2),
                    r.get::<_, i32>(3),
                    r.get(4),
                ) {
                    out.push((id, l, s, log != 0, txt));
                }
            }
        }
        out
    }

    pub fn list_configurations(&self) -> Vec<crate::schema::ConfigurationRow> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Ok(mut stmt) = master.prepare(
            "SELECT configuration_id, name, value, minimum, maximum, value_in_use, description, is_dynamic, is_advanced FROM __master_configurations ORDER BY name",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(id), Ok(n), Ok(v), Ok(mn), Ok(mx), Ok(vu), Ok(d), Ok(dy), Ok(ad)) = (
                    r.get(0),
                    r.get(1),
                    r.get(2),
                    r.get(3),
                    r.get(4),
                    r.get(5),
                    r.get(6),
                    r.get::<_, i32>(7),
                    r.get::<_, i32>(8),
                ) {
                    out.push((id, n, v, mn, mx, vu, d, dy != 0, ad != 0));
                }
            }
        }
        out
    }

    pub fn set_configuration(&self, name: &str, value: i32) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let row: Option<(i32, String, i32, i32)> = master
            .query_row(
                "SELECT configuration_id, name, minimum, maximum FROM __master_configurations WHERE name LIKE ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![format!("%{name}%")],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let Some((cid, _cname, min_v, max_v)) = row else {
            return Err(SqlError::new(
                15123,
                16,
                1,
                format!("The configuration option '{name}' does not exist, or it may be an advanced option."),
            ));
        };
        if value < min_v || value > max_v {
            return Err(SqlError::new(
                15129,
                16,
                1,
                format!("'{value}' is not a valid value for configuration option '{name}'."),
            ));
        }
        master
            .execute(
                "UPDATE __master_configurations SET value = ?1, value_in_use = ?1 WHERE configuration_id = ?2",
                params![value, cid],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn set_login_default_db(&self, login: &str, db: &str) -> Result<(), SqlError> {
        if !self.login_exists(login) {
            return Err(SqlError::new(
                15007,
                16,
                1,
                format!("The login '{login}' does not exist."),
            ));
        }
        if login.eq_ignore_ascii_case("sa") {
            return Ok(());
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        master
            .execute(
                "UPDATE __master_logins SET default_database = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![db, login],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn list_logins_detailed(&self) -> Vec<(i32, String, String, String, Vec<u8>)> {
        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        let mut out = vec![(1, "sa".to_string(), "master".to_string(), now, vec![0x01])];
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return out;
        };
        if let Ok(mut stmt) = master.prepare(
            "SELECT rowid, name, default_database, create_date FROM __master_logins ORDER BY rowid",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rid), Ok(name), Ok(ddb), Ok(cd)) = (
                    r.get::<_, i64>(0),
                    r.get::<_, String>(1),
                    r.get::<_, String>(2),
                    r.get::<_, String>(3),
                ) {
                    if name.eq_ignore_ascii_case("sa") {
                        continue;
                    }
                    let id = (rid as i32) + 255;
                    let mut sid = vec![0x01, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05];
                    sid.extend_from_slice(&id.to_le_bytes());
                    out.push((id, name, ddb, cd, sid));
                }
            }
        }
        out
    }

    pub fn list_server_role_members_detailed(&self) -> Vec<(i32, i32, String, String)> {
        let logins = self.login_snapshot();
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Ok(mut stmt) = master.prepare(
            "SELECT r.principal_id, r.name, m.member_name FROM __master_server_role_members m JOIN __master_server_roles r ON r.principal_id = m.role_principal_id",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rid), Ok(rname), Ok(mname)) = (
                    r.get::<_, i32>(0),
                    r.get::<_, String>(1),
                    r.get::<_, String>(2),
                ) {
                    let mid = logins
                        .iter()
                        .find(|(_, n, _)| n.eq_ignore_ascii_case(&mname))
                        .map(|(id, _, _)| *id)
                        .unwrap_or(1);
                    out.push((rid, mid, rname, mname));
                }
            }
        }
        out
    }

    pub fn create_server_role(
        &self,
        name: &str,
        _authorization: Option<&str>,
    ) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let existing: Option<i64> = master
            .query_row(
                "SELECT principal_id FROM __master_server_roles WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .ok();
        if existing.is_some() {
            return Err(SqlError::new(
                15023,
                16,
                1,
                format!("Server role '{name}' already exists."),
            ));
        }
        let next_id: i64 = master
            .query_row(
                "SELECT COALESCE(MAX(CASE WHEN principal_id >= 100 THEN principal_id ELSE 99 END), 99) + 1 FROM __master_server_roles",
                [],
                |r| r.get(0),
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        master
            .execute(
                "INSERT INTO __master_server_roles (principal_id, name, is_fixed_role, owning_principal_id, create_date) VALUES (?1, ?2, 0, 1, ?3)",
                params![next_id, name, now],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn drop_server_role(&self, name: &str, if_exists: bool) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let row: Option<(i64, i64)> = master
            .query_row(
                "SELECT principal_id, is_fixed_role FROM __master_server_roles WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let Some((pid, is_fixed)) = row else {
            if if_exists {
                return Ok(());
            }
            return Err(SqlError::new(
                15151,
                16,
                1,
                format!("Cannot drop the server role '{name}', because it does not exist or you do not have permission."),
            ));
        };
        if is_fixed != 0 {
            return Err(SqlError::new(
                15151,
                16,
                1,
                format!("Cannot drop fixed server role '{name}'."),
            ));
        }
        master
            .execute(
                "DELETE FROM __master_server_role_members WHERE role_principal_id = ?1",
                params![pid],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        master
            .execute(
                "DELETE FROM __master_server_roles WHERE principal_id = ?1",
                params![pid],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn alter_server_role_member(
        &self,
        role: &str,
        add: bool,
        member: &str,
    ) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let role_id: Option<i64> = master
            .query_row(
                "SELECT principal_id FROM __master_server_roles WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![role],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let Some(rid) = role_id else {
            return Err(SqlError::new(
                15007,
                16,
                1,
                format!("The server role '{role}' does not exist."),
            ));
        };
        if !self.login_exists(member) {
            return Err(SqlError::new(
                15007,
                16,
                1,
                format!("The server principal '{member}' is not valid."),
            ));
        }
        if add {
            master
                .execute(
                    "INSERT OR IGNORE INTO __master_server_role_members (role_principal_id, member_name) VALUES (?1, ?2)",
                    params![rid, member],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        } else {
            master
                .execute(
                    "DELETE FROM __master_server_role_members WHERE role_principal_id = ?1 AND member_name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![rid, member],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    }

    pub fn is_server_role_member(&self, role: &str, login: &str) -> Option<bool> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt).ok()?;
        let rid: Option<i64> = master
            .query_row(
                "SELECT principal_id FROM __master_server_roles WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![role],
                |r| r.get(0),
            )
            .ok();
        let rid = rid?;
        if !self.login_exists(login) {
            return None;
        }
        if role.eq_ignore_ascii_case("public") {
            return Some(true);
        }
        let is_mem: bool = master
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM __master_server_role_members WHERE role_principal_id = ?1 AND member_name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                params![rid, login],
                |r| r.get(0),
            )
            .unwrap_or(false);
        Some(is_mem)
    }

    pub fn server_role_snapshot(&self) -> (Vec<String>, Vec<(String, String)>) {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return (Vec::new(), Vec::new());
        };
        let mut roles = Vec::new();
        if let Ok(mut stmt) = master.prepare("SELECT name FROM __master_server_roles")
            && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(n) = r.get::<_, String>(0) {
                    roles.push(n.to_ascii_lowercase());
                }
            }
        }
        let mut members = Vec::new();
        if let Ok(mut stmt) = master.prepare(
            "SELECT r.name, m.member_name FROM __master_server_role_members m JOIN __master_server_roles r ON r.principal_id = m.role_principal_id",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rn), Ok(mn)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                    members.push((rn.to_ascii_lowercase(), mn.to_ascii_lowercase()));
                }
            }
        }
        (roles, members)
    }

    pub fn login_snapshot(&self) -> Vec<(i32, String, Vec<u8>)> {
        let mut out = vec![(1, "sa".to_string(), vec![0x01])];
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return out;
        };
        if let Ok(mut stmt) = master.prepare("SELECT rowid, name FROM __master_logins ORDER BY rowid")
            && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rid), Ok(name)) = (r.get::<_, i64>(0), r.get::<_, String>(1)) {
                    if name.eq_ignore_ascii_case("sa") {
                        continue;
                    }
                    let id = (rid as i32) + 255;
                    let mut sid = vec![0x01, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05];
                    sid.extend_from_slice(&id.to_le_bytes());
                    out.push((id, name.to_ascii_lowercase(), sid));
                }
            }
        }
        out
    }

    pub fn verify_login(&self, username: &str, password: &str) -> Result<(), SqlError> {
        let user = if username.trim().is_empty() {
            "sa"
        } else {
            username.trim()
        };
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let stored: Option<String> = master
            .query_row(
                "SELECT password FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![user],
                |r| r.get(0),
            )
            .ok();
        if let Some(expected) = stored {
            if verify_password_stored(password, &expected) {
                return Ok(());
            }
            return Err(SqlError::new(
                18456,
                14,
                1,
                format!("Login failed for user '{user}'."),
            ));
        }
        let sa_pw = self.sa_password.read().clone();
        if let Some(expected_sa) = sa_pw {
            if user.eq_ignore_ascii_case("sa") && verify_password_stored(password, &expected_sa) {
                return Ok(());
            }
            return Err(SqlError::new(
                18456,
                14,
                1,
                format!("Login failed for user '{user}'."),
            ));
        }
        Ok(())
    }

    pub fn create_sequence(
        &self,
        db_name: &str,
        conn: &Connection,
        schema_name: &str,
        name: &str,
        state: SequenceState,
    ) -> Result<(), SqlError> {
        let schema_id = ensure_schema(conn, schema_name)?;
        let existing: Option<i64> = conn
            .query_row(
                "SELECT object_id FROM __sys_sequences WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![schema_id, name],
                |r| r.get(0),
            )
            .ok();
        if existing.is_some() {
            return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
        }
        conn.execute(
            "INSERT INTO __sys_sequences (schema_id, name, current_value, increment_by, min_value, max_value, is_cycling, has_started) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            params![
                schema_id,
                name,
                state.current,
                state.increment,
                state.min_val,
                state.max_val,
                if state.cycle { 1 } else { 0 }
            ],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        self.sequences.lock().insert(
            (
                db_name.to_ascii_lowercase(),
                schema_name.to_ascii_lowercase(),
                name.to_ascii_lowercase(),
            ),
            state,
        );
        Ok(())
    }

    pub fn drop_sequence(
        &self,
        db_name: &str,
        conn: &Connection,
        schema_name: &str,
        name: &str,
        if_exists: bool,
    ) -> Result<(), SqlError> {
        let schema_id = ensure_schema(conn, schema_name)?;
        let deleted = conn
            .execute(
                "DELETE FROM __sys_sequences WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![schema_id, name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        self.sequences.lock().remove(&(
            db_name.to_ascii_lowercase(),
            schema_name.to_ascii_lowercase(),
            name.to_ascii_lowercase(),
        ));
        if deleted == 0 && !if_exists {
            return Err(SqlError::invalid_object(&format!("{schema_name}.{name}")));
        }
        Ok(())
    }

    pub fn update_sequence_cache(
        &self,
        db_name: &str,
        schema_name: &str,
        name: &str,
        state: Option<SequenceState>,
    ) {
        let key = (
            db_name.to_ascii_lowercase(),
            schema_name.to_ascii_lowercase(),
            name.to_ascii_lowercase(),
        );
        let mut guard = self.sequences.lock();
        if let Some(st) = state {
            guard.insert(key, st);
        } else {
            guard.remove(&key);
        }
    }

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

fn hash_password_argon2(password: &str) -> Result<String, SqlError> {
    let params = Params::new(4096, 2, 1, None)
        .map_err(|e| SqlError::internal(format!("Argon2 params error: {e}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let salt_bytes = Uuid::new_v4();
    let salt = SaltString::encode_b64(salt_bytes.as_bytes())
        .map_err(|e| SqlError::internal(format!("Salt generation failed: {e}")))?;
    argon2
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| SqlError::internal(format!("Password hashing failed: {e}")))
}

fn verify_password_stored(password: &str, stored: &str) -> bool {
    if stored.starts_with("$argon2") {
        let Ok(parsed) = PasswordHash::new(stored) else {
            return false;
        };
        return Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok();
    }
    bool::from(password.as_bytes().ct_eq(stored.as_bytes()))
}

fn resolve_sandboxed_path(
    root: Option<&Path>,
    raw_path: &str,
    allow_file_io: bool,
    create_parent: bool,
) -> Result<PathBuf, SqlError> {
    if !allow_file_io {
        return Err(SqlError::new(
            229,
            14,
            5,
            "File I/O operations (BACKUP/RESTORE/BULK INSERT) are disabled by server policy.",
        ));
    }
    let Some(base) = root else {
        return Ok(PathBuf::from(raw_path));
    };
    if create_parent {
        fs::create_dir_all(base)
            .map_err(|e| SqlError::internal(format!("Cannot create sandbox root: {e}")))?;
    }
    let canon_base = fs::canonicalize(base).map_err(|e| {
        SqlError::new(
            3201,
            16,
            1,
            format!("Server sandbox directory is unavailable: {e}"),
        )
    })?;
    let req = Path::new(raw_path);
    if req.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(SqlError::new(
            3201,
            16,
            1,
            format!("Access to path '{raw_path}' is denied by server sandbox policy."),
        ));
    }
    let candidate = if req.is_relative() {
        canon_base.join(req)
    } else {
        req.to_path_buf()
    };

    if create_parent {
        if let Some(parent) = candidate.parent() {
            // Verify nearest existing ancestor stays within canon_base before creating subdirectories.
            let mut probe = parent.to_path_buf();
            while !probe.exists() {
                if !probe.pop() {
                    break;
                }
            }
            let canon_anc = fs::canonicalize(&probe).map_err(|_| {
                SqlError::new(
                    3201,
                    16,
                    1,
                    format!("Access to path '{raw_path}' is denied by server sandbox policy."),
                )
            })?;
            if !canon_anc.starts_with(&canon_base) {
                return Err(SqlError::new(
                    3201,
                    16,
                    1,
                    format!("Access to path '{raw_path}' is denied by server sandbox policy."),
                ));
            }
            fs::create_dir_all(parent)
                .map_err(|e| SqlError::internal(format!("Cannot create backup directory: {e}")))?;
            let canon_parent = fs::canonicalize(parent).map_err(|_| {
                SqlError::new(
                    3201,
                    16,
                    1,
                    format!("Access to path '{raw_path}' is denied by server sandbox policy."),
                )
            })?;
            if !canon_parent.starts_with(&canon_base) {
                return Err(SqlError::new(
                    3201,
                    16,
                    1,
                    format!("Access to path '{raw_path}' is denied by server sandbox policy."),
                ));
            }
            if let Some(fname) = candidate.file_name() {
                return Ok(canon_parent.join(fname));
            }
        }
        return Err(SqlError::new(
            3201,
            16,
            1,
            format!("Access to path '{raw_path}' is denied by server sandbox policy."),
        ));
    }

    match fs::canonicalize(&candidate) {
        Ok(canon) if canon.starts_with(&canon_base) => Ok(canon),
        Ok(_) => Err(SqlError::new(
            3201,
            16,
            1,
            format!("Access to path '{raw_path}' is denied by server sandbox policy."),
        )),
        Err(_) => {
            if candidate.starts_with(&canon_base) || req.is_relative() {
                Ok(candidate)
            } else {
                Err(SqlError::new(
                    3201,
                    16,
                    1,
                    format!("Access to path '{raw_path}' is denied by server sandbox policy."),
                ))
            }
        }
    }
}

fn remove_file_retry(p: &Path) {
    #[cfg(not(windows))]
    {
        let _ = fs::remove_file(p);
    }
    #[cfg(windows)]
    {
        for attempt in 0..8 {
            match fs::remove_file(p) {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 7 => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return,
            }
        }
    }
}

fn memory_db_uri(instance_tag: &str, key: &str) -> String {
    let encoded = safe_uri_db_key(key);
    format!("file:pockettsql_{instance_tag}_{encoded}?mode=memory&cache=shared")
}

fn safe_uri_db_key(key: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(key.len() * 2);
    for b in key.as_bytes() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn sanitize_db_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
