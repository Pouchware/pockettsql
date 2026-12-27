use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use argon2::password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};
use chrono::Utc;
use pockettsql_types::{CollationInfo, ColumnCryptoMeta, ResultSet, SqlError, SqlServerVersion};
use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::applock::AppLockRegistry;
use crate::broker::BrokerRegistry;
use crate::functions::sequences::{SequenceState, Sequences, sequence_key};
use crate::functions::{
    RuntimeSlot, ServerPrincipalsSnapshot, SessionRuntimeInfo, register_collations_only,
    register_sqlite_extensions, register_sqlite_extensions_with_slot,
};
use crate::locks::{LockManager, SnapshotManager};
use crate::replication::{ReplicationHook, WalArchiver};
use crate::schema::{
    ModuleMeta, SecurityPolicyMeta, TableMeta, TemporalMeta, TriggerMeta, ensure_schema,
    DatabaseRow, initialize_db_catalog, initialize_msdb_agent_tables, store_database_collation,
    stored_database_collation, sync_databases_cache,
    sync_linked_logins_cache, sync_server_principals_cache, sync_servers_cache,
};
use crate::writer::WriteCoordinator;


pub use database_options::{DatabaseOptions, DbTermination};

mod backup_file;
mod database_options;
mod databases;
mod security;
mod recovery;
mod replica_images;
mod storage_keys;
mod storage;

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
            cache_size_kb: -128,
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

#[repr(align(128))]
#[derive(Debug, Default)]
struct QueryStoreShard {
    count_executions: AtomicU64,
    total_duration_us: AtomicU64,
    last_duration_us: AtomicU64,
    last_exec_epoch_ms: AtomicU64,
}

#[derive(Debug)]
pub struct QueryStoreEntry {
    shards: [QueryStoreShard; 8],
    pub dirty: AtomicBool,
}

impl QueryStoreEntry {
    fn new(elapsed_us: u64, now_epoch_ms: u64) -> Self {
        let entry = Self::new_empty();
        entry.shards[0].count_executions.store(1, Ordering::Relaxed);
        entry.shards[0]
            .total_duration_us
            .store(elapsed_us, Ordering::Relaxed);
        entry.shards[0]
            .last_duration_us
            .store(elapsed_us, Ordering::Relaxed);
        entry.shards[0]
            .last_exec_epoch_ms
            .store(now_epoch_ms, Ordering::Relaxed);
        entry.dirty.store(true, Ordering::Release);
        entry
    }

    fn new_empty() -> Self {
        Self {
            shards: std::array::from_fn(|_| QueryStoreShard::default()),
            dirty: AtomicBool::new(false),
        }
    }

    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        let mut count = 0u64;
        let mut total_us = 0u64;
        let mut last_us = 0u64;
        let mut last_ms = 0u64;
        for s in &self.shards {
            count += s.count_executions.load(Ordering::Relaxed);
            total_us += s.total_duration_us.load(Ordering::Relaxed);
            let ms = s.last_exec_epoch_ms.load(Ordering::Relaxed);
            if ms >= last_ms {
                last_ms = ms;
                last_us = s.last_duration_us.load(Ordering::Relaxed);
            }
        }
        (count, total_us, last_us, last_ms)
    }
}

pub struct DbQueryStore {
    pub entries: RwLock<HashMap<String, Arc<QueryStoreEntry>>>,
    pub has_dirty: AtomicBool,
    started_at: std::time::Instant,
    started_epoch_ms: u64,
}

impl Default for DbQueryStore {
    fn default() -> Self {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            entries: RwLock::new(HashMap::new()),
            has_dirty: AtomicBool::new(false),
            started_at: std::time::Instant::now(),
            started_epoch_ms: now_ms,
        }
    }
}

impl DbQueryStore {
    #[inline]
    pub fn epoch_ms_from(&self, instant: std::time::Instant) -> u64 {
        self.started_epoch_ms
            .saturating_add(instant.saturating_duration_since(self.started_at).as_millis() as u64)
    }

    #[inline]
    pub fn record_entry_for_session(
        &self,
        entry: &QueryStoreEntry,
        session_id: u64,
        elapsed_us: u64,
        now_epoch_ms: u64,
    ) {
        self.record_entry_batch_for_session(entry, session_id, 1, elapsed_us, elapsed_us, now_epoch_ms);
    }

    #[inline]
    pub fn record_entry_batch_for_session(
        &self,
        entry: &QueryStoreEntry,
        session_id: u64,
        count: u64,
        total_elapsed_us: u64,
        last_elapsed_us: u64,
        now_epoch_ms: u64,
    ) {
        let s = &entry.shards[(session_id as usize) & 7];
        s.count_executions.fetch_add(count, Ordering::Relaxed);
        s.total_duration_us.fetch_add(total_elapsed_us, Ordering::Relaxed);
        s.last_duration_us.store(last_elapsed_us, Ordering::Relaxed);
        s.last_exec_epoch_ms.store(now_epoch_ms, Ordering::Relaxed);
        if !entry.dirty.load(Ordering::Relaxed) {
            entry.dirty.store(true, Ordering::Release);
        }
        if !self.has_dirty.load(Ordering::Relaxed) {
            self.has_dirty.store(true, Ordering::Release);
        }
    }

    #[inline]
    pub fn record_entry(&self, entry: &QueryStoreEntry, elapsed_us: u64, now_epoch_ms: u64) {
        self.record_entry_for_session(entry, 0, elapsed_us, now_epoch_ms);
    }

    pub fn get_or_create_entry(&self, sql: &str) -> Option<Arc<QueryStoreEntry>> {
        if sql.len() > 2048 {
            return None;
        }
        if let Some(entry) = self.entries.read().get(sql) {
            return Some(Arc::clone(entry));
        }
        let mut entries = self.entries.write();
        if let Some(entry) = entries.get(sql) {
            return Some(Arc::clone(entry));
        }
        if entries.len() >= 1024 {
            return None;
        }
        let entry = Arc::new(QueryStoreEntry::new_empty());
        entries.insert(sql.to_string(), Arc::clone(&entry));
        Some(entry)
    }

    pub fn record_fast(&self, sql: &str, elapsed_us: u64, now_epoch_ms: u64) {
        if sql.len() > 2048 {
            return;
        }
        if let Some(entry) = self.entries.read().get(sql) {
            self.record_entry(entry, elapsed_us, now_epoch_ms);
            return;
        }
        let mut entries = self.entries.write();
        if let Some(entry) = entries.get(sql) {
            self.record_entry(entry, elapsed_us, now_epoch_ms);
            return;
        }
        if entries.len() >= 1024 {
            return;
        }
        entries.insert(
            sql.to_string(),
            Arc::new(QueryStoreEntry::new(elapsed_us, now_epoch_ms)),
        );
        if !self.has_dirty.load(Ordering::Relaxed) {
            self.has_dirty.store(true, Ordering::Release);
        }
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
    pub cascades: HashMap<(i64, bool), Arc<[crate::CascadeMeta]>>,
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
        self.cascades.clear();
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

struct DbWriteEpoch {
    current: Arc<AtomicU64>,
    checkpointed: AtomicU64,
}

impl DbWriteEpoch {
    fn new() -> Self {
        Self {
            current: Arc::new(AtomicU64::new(1)),
            checkpointed: AtomicU64::new(1),
        }
    }
}

pub struct Instance {
    mode: StorageMode,
    /// Keeps in-memory SQLite databases alive for the lifetime of this `Instance`.
    mem_anchors: Mutex<HashMap<String, Connection>>,
    storage_keys: RwLock<HashMap<String,String>>,
    catalog_lock: Mutex<()>,
    initialized_dbs: Mutex<HashMap<String, u64>>,
    db_catalog_version: AtomicU64,
    db_schema_versions: RwLock<HashMap<String, Arc<AtomicU64>>>,
    db_write_epochs: RwLock<HashMap<String, DbWriteEpoch>>,
    checkpoint_conns: Mutex<HashMap<String, Connection>>,
    wal_reset_epoch: Arc<AtomicU64>,
    db_catalog_caches: RwLock<HashMap<String, Arc<DbCatalogCache>>>,
    query_stores: RwLock<HashMap<String, Arc<DbQueryStore>>>,
    databases_cache: RwLock<Option<(u64, Vec<DatabaseRow>)>>,
    linked_servers_version: AtomicU64,
    linked_servers_cache: RwLock<Option<(u64, Vec<LinkedServerConfig>)>>,
    synced_servers_dbs: Mutex<HashMap<String, u64>>,
    has_wal_archiver_flag: AtomicBool,
    has_replication_hook_flag: AtomicBool,
    sa_hmac_key: [u8; 32],
    sa_password: RwLock<Option<[u8; 32]>>,
    has_user_logins: AtomicBool,
    server_version: RwLock<SqlServerVersion>,
    storage_config: RwLock<StorageConfig>,
    file_io_policy: RwLock<FileIoPolicy>,
    sequences: Arc<Sequences>,
    pub app_locks: Arc<AppLockRegistry>,
    pub broker: BrokerRegistry,
    pub write_coordinator: Arc<WriteCoordinator>,
    next_session_id: AtomicU64,
    pub lock_manager: Arc<LockManager>,
    pub activity: Arc<crate::activity::ServerActivity>,
    pub snapshot_manager: SnapshotManager,
    pub database_options: Arc<DatabaseOptions>,
    wal_archiver: RwLock<Arc<WalArchiver>>,
    replication_hook: RwLock<Option<Arc<dyn ReplicationHook>>>,
    tde_master_key: RwLock<Option<String>>,
    restoring_dbs: RwLock<HashMap<String, recovery::Phase>>,
    restore_lock: RwLock<()>,
    db_users: Mutex<HashMap<String, std::sync::Weak<()>>>,
    db_access: Mutex<HashMap<String, recovery::DbAccessEntry>>,
    evicted_sessions: Mutex<HashMap<u64, Vec<(String, i32)>>>,
    log_backup_watermarks: RwLock<HashMap<String, u64>>,
    linked_server_client: RwLock<Option<Arc<dyn LinkedServerClient>>>,
    next_tx_id: AtomicI64,
    server_principals: Arc<RwLock<ServerPrincipalsSnapshot>>,
}

fn new_boot_hmac_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    if getrandom::fill(&mut key).is_err() {
        let u1 = Uuid::new_v4();
        let u2 = Uuid::new_v4();
        key[..16].copy_from_slice(u1.as_bytes());
        key[16..].copy_from_slice(u2.as_bytes());
    }
    key
}

fn hmac_sha256(key: &[u8; 32], msg: &[u8]) -> [u8; 32] {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub(super) fn disable_lookaside(conn: &Connection) {
    unsafe {
        let _ = rusqlite::ffi::sqlite3_db_config(
            conn.handle(),
            rusqlite::ffi::SQLITE_DBCONFIG_LOOKASIDE,
            std::ptr::null_mut::<std::ffi::c_void>(),
            0 as std::ffi::c_int,
            0 as std::ffi::c_int,
        );
    }
}

fn init_sqlite_global_perf_config() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| unsafe {
        // Disable SQLite's global memstatus mutex (SQLITE_MUTEX_STATIC_MEM) for multi-core scaling.
        let _ = rusqlite::ffi::sqlite3_config(
            rusqlite::ffi::SQLITE_CONFIG_MEMSTATUS,
            0 as std::ffi::c_int,
        );
        // Shrink per-connection SQLite lookaside from default ~120 KiB to 16 KiB (256 B x 64 slots).
        let _ = rusqlite::ffi::sqlite3_config(
            rusqlite::ffi::SQLITE_CONFIG_LOOKASIDE,
            256 as std::ffi::c_int,
            64 as std::ffi::c_int,
        );
    });
}

impl Instance {
    /// Lock ownership and session metadata share the lifetime of the instance,
    /// including when multiple embedded engines attach to it.
    pub fn allocate_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn in_memory() -> Result<Arc<Self>, SqlError> {
        init_sqlite_global_perf_config();
        let tag = Uuid::new_v4().simple().to_string();
        let lock_manager = Arc::new(LockManager::new());
        let write_coordinator = Arc::new(WriteCoordinator::new());
        let wal_reset_epoch = write_coordinator.wal_reset_epoch_handle();
        let inst = Arc::new(Self {
            mode: StorageMode::Memory { instance_tag: tag },
            mem_anchors: Mutex::new(HashMap::new()),
            storage_keys: RwLock::new(HashMap::new()),
            catalog_lock: Mutex::new(()),
            initialized_dbs: Mutex::new(HashMap::new()),
            db_catalog_version: AtomicU64::new(1),
            db_schema_versions: RwLock::new(HashMap::new()),
            db_write_epochs: RwLock::new(HashMap::new()),
            checkpoint_conns: Mutex::new(HashMap::new()),
            wal_reset_epoch,
            db_catalog_caches: RwLock::new(HashMap::new()),
            query_stores: RwLock::new(HashMap::new()),
            databases_cache: RwLock::new(None),
            linked_servers_version: AtomicU64::new(1),
            linked_servers_cache: RwLock::new(None),
            synced_servers_dbs: Mutex::new(HashMap::new()),
            has_wal_archiver_flag: AtomicBool::new(false),
            has_replication_hook_flag: AtomicBool::new(false),
            sa_hmac_key: new_boot_hmac_key(),
            sa_password: RwLock::new(None),
            has_user_logins: AtomicBool::new(false),
            server_version: RwLock::new(SqlServerVersion::Sql2022),
            storage_config: RwLock::new(StorageConfig::default()),
            file_io_policy: RwLock::new(FileIoPolicy::default()),
            sequences: Arc::default(),
            app_locks: Arc::new(AppLockRegistry::new()),
            broker: BrokerRegistry::new(),
            write_coordinator,
            next_session_id: AtomicU64::new(51),
            activity: Arc::new(crate::activity::ServerActivity::new(Arc::clone(&lock_manager))),
            lock_manager,
            snapshot_manager: SnapshotManager::new(),
            database_options: Arc::default(),
            wal_archiver: RwLock::new(Arc::new(WalArchiver::new(None)?)),
            replication_hook: RwLock::new(None),
            tde_master_key: RwLock::new(None),
            restoring_dbs: RwLock::new(HashMap::new()),
            restore_lock: RwLock::new(()),
            db_users: Mutex::new(HashMap::new()),
            db_access: Mutex::new(HashMap::new()),
            evicted_sessions: Mutex::new(HashMap::new()),
            log_backup_watermarks: RwLock::new(HashMap::new()),
            linked_server_client: RwLock::new(None),
            next_tx_id: AtomicI64::new(100),
            server_principals: Arc::new(RwLock::new(ServerPrincipalsSnapshot::default())),
        });
        inst.bootstrap()?;
        Ok(inst)
    }

    pub fn open_dir(dir: impl AsRef<Path>) -> Result<Arc<Self>, SqlError> {
        init_sqlite_global_perf_config();
        let path = dir.as_ref().to_path_buf();
        fs::create_dir_all(&path)
            .map_err(|e| SqlError::internal(format!("Cannot create data directory: {e}")))?;
        let lock_manager = Arc::new(LockManager::new());
        let write_coordinator = Arc::new(WriteCoordinator::new());
        let wal_reset_epoch = write_coordinator.wal_reset_epoch_handle();
        let inst = Arc::new(Self {
            mode: StorageMode::Directory(path),
            mem_anchors: Mutex::new(HashMap::new()),
            storage_keys: RwLock::new(HashMap::new()),
            catalog_lock: Mutex::new(()),
            initialized_dbs: Mutex::new(HashMap::new()),
            db_catalog_version: AtomicU64::new(1),
            db_schema_versions: RwLock::new(HashMap::new()),
            db_write_epochs: RwLock::new(HashMap::new()),
            checkpoint_conns: Mutex::new(HashMap::new()),
            wal_reset_epoch,
            db_catalog_caches: RwLock::new(HashMap::new()),
            query_stores: RwLock::new(HashMap::new()),
            databases_cache: RwLock::new(None),
            linked_servers_version: AtomicU64::new(1),
            linked_servers_cache: RwLock::new(None),
            synced_servers_dbs: Mutex::new(HashMap::new()),
            has_wal_archiver_flag: AtomicBool::new(false),
            has_replication_hook_flag: AtomicBool::new(false),
            sa_hmac_key: new_boot_hmac_key(),
            sa_password: RwLock::new(None),
            has_user_logins: AtomicBool::new(false),
            server_version: RwLock::new(SqlServerVersion::Sql2022),
            storage_config: RwLock::new(StorageConfig::default()),
            file_io_policy: RwLock::new(FileIoPolicy::default()),
            sequences: Arc::default(),
            app_locks: Arc::new(AppLockRegistry::new()),
            broker: BrokerRegistry::new(),
            write_coordinator,
            next_session_id: AtomicU64::new(51),
            activity: Arc::new(crate::activity::ServerActivity::new(Arc::clone(&lock_manager))),
            lock_manager,
            snapshot_manager: SnapshotManager::new(),
            database_options: Arc::default(),
            wal_archiver: RwLock::new(Arc::new(WalArchiver::new(None)?)),
            replication_hook: RwLock::new(None),
            tde_master_key: RwLock::new(None),
            restoring_dbs: RwLock::new(HashMap::new()),
            restore_lock: RwLock::new(()),
            db_users: Mutex::new(HashMap::new()),
            db_access: Mutex::new(HashMap::new()),
            evicted_sessions: Mutex::new(HashMap::new()),
            log_backup_watermarks: RwLock::new(HashMap::new()),
            linked_server_client: RwLock::new(None),
            next_tx_id: AtomicI64::new(100),
            server_principals: Arc::new(RwLock::new(ServerPrincipalsSnapshot::default())),
        });
        inst.bootstrap()?;
        inst.sync_tde_vfs_registry();
        Ok(inst)
    }

    pub fn set_tde_master_key(&self, key: Option<String>) {
        let cleaned = key.filter(|s| !s.is_empty());
        let changed = {
            let mut w = self.tde_master_key.write();
            let diff = *w != cleaned;
            *w = cleaned;
            diff
        };
        if changed {
            self.sync_tde_vfs_registry();
        }
    }

    pub fn sync_tde_vfs_registry(&self) {
        let StorageMode::Directory(dir) = &self.mode else {
            return;
        };
        let key_opt = self.tde_master_key().map(|mk| crate::tde::derive_key_256(&mk));
        if key_opt.is_none() && !crate::aes_vfs::has_registered_encrypted_paths() {
            return;
        }
        let Ok(master) = self.open_internal_master_db() else {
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
            let Some(safe) = self.storage_key(&name) else { continue };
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
        let master = self.open_internal_master_db()?;
        let flag: Option<i64> = master
            .query_row(
                "SELECT COALESCE(is_tde_encrypted, 0) FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![db_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| SqlError::internal(format!("Cannot read encryption state: {e}")))?;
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
        self.evict_checkpoint_conn(&canonical);
        let _guard = self.catalog_lock.lock();

        let safe = self.storage_key(&canonical).ok_or_else(|| SqlError::database_not_found(&canonical))?;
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
                prepare_journal_transition(&cur_conn, Duration::from_secs(15))?;
            }
            // SQLite owns all sidecars. Never unlink a live WAL or rollback
            // journal manually when another connection may still own it.
            for suffix in ["-wal", "-journal"] {
                let mut path = p.as_os_str().to_owned();
                path.push(suffix);
                match fs::metadata(path) {
                    Ok(meta) if meta.len() > 0 => return Err(SqlError::internal("Unexpected nonempty journal after checkpoint.")),
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound =>
                        return Err(SqlError::internal(format!("Journal inspection failed: {e}"))),
                    _ => {}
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

        let master = self.open_internal_master_db()?;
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
        // Retire read snapshots before readers can observe the new version.
        self.bump_db_write_epoch(db_name);
        let h = self.db_schema_version_handle(db_name);
        h.fetch_add(1, Ordering::Release);
    }

    pub fn db_write_epoch_handle(&self, db_name: &str) -> Arc<AtomicU64> {
        let key = db_name.to_ascii_lowercase();
        if let Some(h) = self.db_write_epochs.read().get(&key) {
            return Arc::clone(&h.current);
        }
        let mut guard = self.db_write_epochs.write();
        Arc::clone(
            &guard
                .entry(key)
                .or_insert_with(DbWriteEpoch::new)
                .current,
        )
    }

    #[inline]
    pub fn bump_db_write_epoch(&self, db_name: &str) {
        let key = db_name.to_ascii_lowercase();
        if let Some(h) = self.db_write_epochs.read().get(&key) {
            h.current.fetch_add(1, Ordering::Release);
            return;
        }
        let mut guard = self.db_write_epochs.write();
        guard
            .entry(key)
            .or_insert_with(DbWriteEpoch::new)
            .current
            .fetch_add(1, Ordering::Release);
    }

    /// Monotonic epoch bumped whenever any database's WAL exceeds the soft cap
    /// (`WAL_SOFT_CAP_FRAMES`) so sessions can release idle `BEGIN DEFERRED`
    /// read snapshots and allow SQLite to wrap `-wal` back to frame 1.
    #[inline]
    pub fn wal_reset_epoch(&self) -> u64 {
        self.wal_reset_epoch.load(Ordering::Acquire)
    }

    #[inline]
    pub fn wal_reset_epoch_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.wal_reset_epoch)
    }

    /// Returns `true` iff this is a Directory-mode instance and at least one
    /// database has commits newer than its last clean passive checkpoint.
    #[inline]
    pub fn has_dirty_dbs(&self) -> bool {
        if !matches!(self.mode, StorageMode::Directory(_)) {
            return false;
        }
        let guard = self.db_write_epochs.read();
        guard
            .values()
            .any(|e| e.current.load(Ordering::Acquire) > e.checkpointed.load(Ordering::Acquire))
    }

    pub(super) fn evict_checkpoint_conn(&self, db_name: &str) {
        self.checkpoint_conns
            .lock()
            .remove(&db_name.to_ascii_lowercase());
    }

    pub(super) fn clear_checkpoint_conns(&self) {
        self.checkpoint_conns.lock().clear();
    }

    #[inline]
    pub fn has_unsaved_sequences(&self) -> bool {
        self.sequences.has_unsaved()
    }

    /// Keep the sequence values of a database on disk. A busy file keeps
    /// them for the next statement.
    pub fn save_sequences(&self, db: &str, conn: &Connection) {
        if self.sequences.has_unsaved() && self.is_directory_mode() && conn.is_autocommit() {
            let _wait = crate::storage_wait::StorageWait::enter(Duration::ZERO, &Arc::default());
            let _ = self.sequences.save(&db.to_ascii_lowercase(), conn, false);
        }
    }

    pub fn is_directory_mode(&self) -> bool {
        matches!(self.mode, StorageMode::Directory(_))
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
                let (cnt, tot_us, last_us, last_ms) = entry.snapshot();
                out.push((sql.clone(), cnt, tot_us, last_us, last_ms));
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
        if let Some(path) = &dir {
            WalArchiver::recover_pending(path, |db| {
                let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(db, "sa")));
                self.open_raw_db(db, rt)
            })?;
        }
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
        // Ephemeral in-memory `--sa-password` uses a per-boot random 32-byte key + HMAC-SHA256
        // (constant-time verified) so startup and `sa` logins avoid 4 MiB Argon2id spikes per thread.
        // Persistent on-disk `__master_logins` remain Argon2id-hashed.
        let mac = password.map(|pw| hmac_sha256(&self.sa_hmac_key, pw.as_bytes()));
        *self.sa_password.write() = mac;
    }

    /// Returns `true` if `msdb` has been initialized in this process or already exists on disk.
    pub fn has_msdb_initialized(&self) -> bool {
        if self.initialized_dbs.lock().contains_key("msdb") {
            return true;
        }
        matches!(&self.mode, StorageMode::Directory(dir) if dir.join("msdb.db").exists())
    }

    pub fn set_storage_config(&self, cfg: StorageConfig) {
        self.write_coordinator.set_window_us(cfg.group_commit_window_us);
        *self.storage_config.write() = cfg;
        self.clear_checkpoint_conns();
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
        if *self.server_version.read() == version {
            return;
        }
        *self.server_version.write() = version;
        let def_compat = version.default_compat_level();
        if let Ok(master) = self.open_internal_master_db() {
            let _ = master.execute(
                "UPDATE __master_databases SET compatibility_level = ?1 WHERE name IN ('master', 'tempdb', 'model', 'msdb')",
                params![def_compat],
            );
            let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
            if let Ok(dbs) = self.list_databases_from(&master) {
                let _ = sync_databases_cache(&master, &dbs);
                *self.databases_cache.write() = Some((ver, dbs));
            }
            self.initialized_dbs.lock().insert("master".to_string(), ver);
        }
    }

    fn bootstrap(&self) -> Result<(), SqlError> {
        let _guard = self.catalog_lock.lock();
        let master = self.open_internal_master_db()?;
        if matches!(self.mode, StorageMode::Directory(_)) {
            let cur_mode: String = master
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .unwrap_or_default();
            if !cur_mode.eq_ignore_ascii_case("wal") {
                master
                    .execute_batch("PRAGMA journal_mode = WAL;")
                    .map_err(|e| SqlError::internal(e.to_string()))?;
            }
        }
        let cur_schema_ver = crate::schema::catalog_schema_version(&master)?;
        let needs_ddl = cur_schema_ver < crate::schema::CATALOG_SCHEMA_VERSION;
        if needs_ddl {
            crate::schema::catalog_transaction(&master, |master| {
                master
                    .execute_batch(
                        r#"
                        CREATE TABLE IF NOT EXISTS __master_databases (
                            database_id INTEGER PRIMARY KEY AUTOINCREMENT,
                            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
                            create_date TEXT NOT NULL,
                            compatibility_level INTEGER NOT NULL DEFAULT 160,
                            collation_name TEXT NOT NULL DEFAULT 'SQL_Latin1_General_CP1_CI_AS'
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
                        CREATE TABLE IF NOT EXISTS __master_server_permissions (
                            grantee_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
                            permission_name TEXT NOT NULL,
                            state TEXT NOT NULL,
                            PRIMARY KEY (grantee_name, permission_name)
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
                    "ALTER TABLE __master_databases ADD COLUMN collation_name TEXT NOT NULL DEFAULT 'SQL_Latin1_General_CP1_CI_AS'",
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
                self.load_restore_state(master)?;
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
                master
                    .execute_batch(database_options::TABLE)
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                self.load_database_options(master)?;
                self.load_storage_keys(master)?;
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
                Ok(())
            })?;
            // Ensure master's own catalog tables exist (runs its own transaction and sets user_version).
            self.initialize_storage_catalog("master", &master)?;
            let dbs = self.list_databases_from(&master)?;
            sync_databases_cache(&master, &dbs)?;
            let ver = self.db_catalog_version.load(Ordering::Acquire);
            *self.databases_cache.write() = Some((ver, dbs));
        } else {
            self.load_restore_state_fast(&master)?;
            self.load_database_options(&master)?;
            self.load_storage_keys(&master)?;
            initialize_db_catalog(&master)?;
            self.load_sequences("master", &master)?;
            let dbs = self.list_databases_from(&master)?;
            let ver = self.db_catalog_version.load(Ordering::Acquire);
            *self.databases_cache.write() = Some((ver, dbs));
        }
        let linked = self.list_linked_servers_from(&master)?;
        let linked_ver = self.linked_servers_version.load(Ordering::Acquire);
        *self.linked_servers_cache.write() = Some((linked_ver, linked));
        // Populate principals & has_user_logins from this same master connection without
        // bumping db_catalog_version (keeping master's initialized_dbs entry valid).
        self.refresh_principals_from(&master, false);
        let ver = self.db_catalog_version.load(Ordering::Acquire);
        self.initialized_dbs.lock().insert("master".to_string(), ver);
        // `msdb` is initialized lazily on first access in `ensure_db_initialized`.
        Ok(())
    }

    /// Lightweight `master` connection for internal catalog metadata reads/writes.
    /// Skips registering ~400 T-SQL UDFs, uses 0 lookaside, `cache_size = -64`, and `mmap_size = 0`.
    pub(super) fn open_internal_master_db(&self) -> Result<Connection, SqlError> {
        let key = "master".to_string();
        let mut conn = match &self.mode {
            StorageMode::Memory { instance_tag } => {
                let uri = memory_db_uri(instance_tag, &key);
                let mut anchors = self.mem_anchors.lock();
                if !anchors.contains_key(&key) {
                    let anchor = Connection::open_with_flags(
                        &uri,
                        OpenFlags::SQLITE_OPEN_READ_WRITE
                            | OpenFlags::SQLITE_OPEN_CREATE
                            | OpenFlags::SQLITE_OPEN_URI
                            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    )
                    .map_err(|e| SqlError::internal(format!("Failed to open memory db 'master': {e}")))?;
                    disable_lookaside(&anchor);
                    anchor.set_prepared_statement_cache_capacity(0);
                    anchor
                        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA cache_size = -16; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 15000;")
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    anchors.insert(key.clone(), anchor);
                }
                let conn = Connection::open_with_flags(
                    &uri,
                    OpenFlags::SQLITE_OPEN_READ_WRITE
                        | OpenFlags::SQLITE_OPEN_CREATE
                        | OpenFlags::SQLITE_OPEN_URI
                        | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .map_err(|e| SqlError::internal(format!("Failed to open memory db 'master': {e}")))?;
                disable_lookaside(&conn);
                conn.execute_batch("PRAGMA synchronous = OFF; PRAGMA cache_size = -64; PRAGMA temp_store = MEMORY;")
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                conn
            }
            StorageMode::Directory(dir) => {
                let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                let path = dir.join("master.db");
                let c = Connection::open_with_flags(&path, flags)
                    .map_err(|e| SqlError::internal(format!("Failed to open db 'master': {e}")))?;
                disable_lookaside(&c);
                let sc = *self.storage_config.read();
                let sync_kw = match sc.synchronous {
                    SyncMode::Full => "FULL",
                    SyncMode::Normal => "NORMAL",
                };
                let pragmas = format!(
                    "PRAGMA synchronous = {sync_kw}; PRAGMA cache_size = -64; PRAGMA wal_autocheckpoint = {}; PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 0;",
                    sc.wal_autocheckpoint
                );
                c.execute_batch(&pragmas)
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                c
            }
        };
        conn.set_prepared_statement_cache_capacity(8);
        register_collations_only(&conn)
            .map_err(|e| SqlError::internal(format!("Failed to register SQLite collations: {e}")))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .and_then(|()| conn.busy_handler(Some(crate::storage_wait::StorageWait::pause as fn(i32) -> bool)))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(conn)
    }

    fn open_raw_db(
        &self,
        db_name: &str,
        runtime: Arc<RwLock<SessionRuntimeInfo>>,
    ) -> Result<Connection, SqlError> {
        self.open_raw_db_with_slot(db_name, RuntimeSlot::new(runtime))
    }

    fn open_raw_db_with_slot(
        &self,
        db_name: &str,
        runtime: RuntimeSlot,
    ) -> Result<Connection, SqlError> {
        let key = self.storage_key(db_name).ok_or_else(|| SqlError::database_not_found(db_name))?;
        let create = matches!(key.as_str(), "master" | "model" | "msdb" | "tempdb");
        self.open_storage_db(db_name, runtime, key, create)
    }

    fn open_storage_db(&self, db_name: &str, runtime: RuntimeSlot, key: String, create: bool) -> Result<Connection, SqlError> {
        // Keep `master` on the hot shared-mmap / normal-cache path: default sessions
        // without `CREATE DATABASE` store user tables in `master`, and one shared mmap
        // on an idle <500 KiB `master.db` adds negligible RssFile.
        let is_cold_sys_db = matches!(key.as_str(), "tempdb" | "model" | "msdb");
        let mut conn = match &self.mode {
            StorageMode::Memory { instance_tag } => {
                let uri = memory_db_uri(instance_tag, &key);
                let mut anchors = self.mem_anchors.lock();
                if !anchors.contains_key(&key) {
                    let anchor = Connection::open_with_flags(
                        &uri,
                        OpenFlags::SQLITE_OPEN_READ_WRITE
                            | OpenFlags::SQLITE_OPEN_CREATE
                            | OpenFlags::SQLITE_OPEN_URI
                            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    )
                    .map_err(|e| SqlError::internal(format!("Failed to open memory db '{db_name}': {e}")))?;
                    disable_lookaside(&anchor);
                    anchor.set_prepared_statement_cache_capacity(0);
                    anchor
                        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA cache_size = -16; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 15000;")
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    anchors.insert(key.clone(), anchor);
                }
                let conn = Connection::open_with_flags(
                    &uri,
                    OpenFlags::SQLITE_OPEN_READ_WRITE
                        | OpenFlags::SQLITE_OPEN_CREATE
                        | OpenFlags::SQLITE_OPEN_URI
                        | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .map_err(|e| SqlError::internal(format!("Failed to open memory db '{db_name}': {e}")))?;
                if is_cold_sys_db {
                    disable_lookaside(&conn);
                    conn.execute_batch("PRAGMA synchronous = OFF; PRAGMA cache_size = -64; PRAGMA temp_store = MEMORY;")
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                } else {
                    conn.execute_batch("PRAGMA synchronous = OFF; PRAGMA temp_store = MEMORY;")
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                }
                conn
            }
            StorageMode::Directory(dir) => {
                let safe = key;
                // Connections are `!Sync` and exclusively owned by one session/worker at a time;
                // `sqlite3_interrupt` uses an atomic store and does not rely on `db->mutex`.
                let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                if create { flags |= OpenFlags::SQLITE_OPEN_CREATE; }
                let path = dir.join(format!("{safe}.db"));
                let mut use_aes = crate::aes_vfs::is_registered_encrypted_path(&path);
                if !create && !use_aes && self.is_user_db_marked_tde(db_name)? {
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
                        flags,
                        crate::aes_vfs::AES_VFS_NAME,
                    )
                } else if !is_cold_sys_db && crate::shared_mmap_vfs::is_available() {
                    crate::shared_mmap_vfs::ensure_shared_mmap_vfs_registered();
                    Connection::open_with_flags_and_vfs(
                        &path,
                        flags,
                        crate::shared_mmap_vfs::SHARED_MMAP_VFS_NAME,
                    )
                } else {
                    Connection::open_with_flags(&path, flags)
                }
                .map_err(|e| SqlError::internal(format!("Failed to open db '{db_name}': {e}")))?;
                if is_cold_sys_db {
                    disable_lookaside(&c);
                }
                let sc = *self.storage_config.read();
                let sync_kw = match sc.synchronous {
                    SyncMode::Full => "FULL",
                    SyncMode::Normal => "NORMAL",
                };
                let cache_kb = if is_cold_sys_db { -64 } else { sc.cache_size_kb };
                let mmap_pragma = if use_aes {
                    ""
                } else if is_cold_sys_db {
                    " PRAGMA mmap_size = 0;"
                } else {
                    " PRAGMA mmap_size = 268435456;"
                };
                let pragmas = format!(
                    "PRAGMA synchronous = {sync_kw}; PRAGMA cache_size = {cache_kb}; PRAGMA wal_autocheckpoint = {}; PRAGMA temp_store = MEMORY;{mmap_pragma}",
                    sc.wal_autocheckpoint
                );
                c.execute_batch(&pragmas)
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                c
            }
        };

        conn.set_prepared_statement_cache_capacity(16);

        register_sqlite_extensions_with_slot(&conn, runtime.clone())
            .and_then(|()| crate::functions::sequences::register(&conn, runtime, Arc::clone(&self.sequences)))
            .map_err(|e| SqlError::internal(format!("Failed to register SQLite extensions: {e}")))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .and_then(|()| conn.busy_handler(Some(crate::storage_wait::StorageWait::pause as fn(i32) -> bool)))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(conn)
    }

    fn list_databases_from(&self, master: &Connection) -> Result<Vec<DatabaseRow>, SqlError> {
        let mut stmt = master
            .prepare("SELECT database_id, name, create_date, compatibility_level, collation_name FROM __master_databases ORDER BY database_id ASC")
            .map_err(crate::schema::storage_error)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(crate::schema::storage_error)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(crate::schema::storage_error)?);
        }
        Ok(out)
    }

    pub fn list_databases(&self) -> Result<Vec<DatabaseRow>, SqlError> {
        let cur_ver = self.db_catalog_version.load(Ordering::Acquire);
        if let Some((ver, rows)) = self.databases_cache.read().as_ref()
            && *ver == cur_ver
        {
            return Ok(rows.clone());
        }
        let master = self.open_internal_master_db()?;
        let rows = crate::schema::retry_locked(|| self.list_databases_from(&master))?;
        let post_ver = self.db_catalog_version.load(Ordering::Acquire);
        if post_ver == cur_ver {
            *self.databases_cache.write() = Some((cur_ver, rows.clone()));
        }
        Ok(rows)
    }

    pub fn resolve_database_name(&self, name: &str) -> Result<Option<String>, SqlError> {
        let dbs = self.list_databases()?;
        Ok(dbs
            .into_iter()
            .find(|(_, n, ..)| n.eq_ignore_ascii_case(name))
            .map(|(_, n, ..)| n))
    }


}

fn hash_password_argon2(password: &str) -> Result<String, SqlError> {
    let params = Params::new(4096, 2, 1, None)
        .map_err(|e| SqlError::internal(format!("Argon2 params error: {e}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    argon2
        .hash_password(password.as_bytes())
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

/// SQLite can return BUSY immediately for a journal-mode lock upgrade
/// without invoking the busy handler. Restart the entire checkpoint step,
/// bounded by one deadline. No file transformation has started here.
fn prepare_journal_transition(conn: &Connection, timeout: Duration) -> Result<(), SqlError> {
    let deadline = std::time::Instant::now() + timeout;
    let mut delay = Duration::from_millis(2);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        conn.busy_timeout(remaining.min(Duration::from_millis(250)))
            .map_err(|e| SqlError::internal(format!("TDE busy_timeout failed: {e}")))?;
        let transition = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get::<_,i64>(0))
            .and_then(|busy| {
                if busy != 0 {
                    return Ok(false);
                }
                conn.query_row("PRAGMA journal_mode = DELETE", [], |r| {
                    Ok(r.get::<_,String>(0)?.eq_ignore_ascii_case("delete"))
                })
            });
        match transition {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) if matches!(e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)) => {}
            Err(e) => return Err(SqlError::internal(format!("TDE journal transition failed: {e}"))),
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(SqlError::internal("TDE requires exclusive access to switch out of WAL mode."));
        }
        std::thread::sleep(delay.min(left));
        delay = (delay * 2).min(Duration::from_millis(100));
    }
}

fn remove_file_retry(p: &Path) -> Result<(), SqlError> {
    let mut retries = if cfg!(windows) { 7 } else { 0 };
    loop {
        match fs::remove_file(p) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && retries > 0 => {
                retries -= 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(SqlError::internal(format!(
                "Database dropped but storage cleanup failed for {}: {e}", p.display()
            ))),
        }
    }
}

fn memory_db_uri(instance_tag: &str, key: &str) -> String {
    let encoded = safe_uri_db_key(key);
    crate::mem_vfs::uri(&format!("{instance_tag}/{encoded}"))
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

#[cfg(test)]
mod journal_transition_tests {
    use super::*;

    #[test]
    fn pinned_reader_prevents_transition_until_its_connection_closes() {
        let dir = std::env::temp_dir().join(format!("pql_journal_{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("data.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE data(k INTEGER); INSERT INTO data VALUES(1);").unwrap();
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN; SELECT * FROM data;").unwrap();
        conn.execute_batch("INSERT INTO data VALUES(2)").unwrap();
        assert!(prepare_journal_transition(&conn, Duration::from_millis(20)).is_err());
        assert_eq!(reader.query_row("SELECT COUNT(*) FROM data", [], |r| r.get::<_,i64>(0)).unwrap(), 1);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(reader);
        });
        prepare_journal_transition(&conn, Duration::from_secs(3)).unwrap();
        release.join().unwrap();
        drop(conn);
        let reopened = Connection::open(&path).unwrap();
        assert_eq!(reopened.query_row("PRAGMA journal_mode", [], |r| r.get::<_,String>(0)).unwrap(), "delete");
        assert_eq!(reopened.query_row("SELECT SUM(k) FROM data", [], |r| r.get::<_,i64>(0)).unwrap(), 3);
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }
}
