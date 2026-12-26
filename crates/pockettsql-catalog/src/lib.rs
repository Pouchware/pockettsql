pub mod activity;
pub mod aes_vfs;
pub mod mem_vfs;
pub mod shared_mmap_vfs;
pub mod applock;
pub mod broker;
pub mod change_capture;
pub mod change_tracking;
pub mod fts;
pub mod functions;
pub mod hierarchy;
pub mod instance;
pub mod locks;
pub mod storage_wait;
pub mod replication;
pub mod schema;
pub mod spatial;
pub mod tde;
pub mod tz;
pub mod writer;
pub mod for_xml;
pub mod xml;

pub use applock::{AppLockRegistry, LockOwner};
pub use broker::BrokerRegistry;
pub use change_capture::{encode_lsn, prune_expired_retention};
pub use change_tracking::set_database_change_tracking_options;
pub use functions::sequences::DEFAULT_CACHE as DEFAULT_SEQUENCE_CACHE;
pub use functions::{
    ClockScope, ContextEntry, RuntimeSlot, SequenceState, ServerPrincipalsSnapshot, SessionClock,
    SessionRuntimeInfo, parse_datetime_any, register_collations_only, register_sqlite_extensions,
    register_sqlite_extensions_with_slot,
};
pub use instance::{
    DbCatalogCache, DbQueryStore, FileIoPolicy, Instance, LinkedServerClient, LinkedServerConfig,
    QueryStoreEntry,
    StorageConfig, StorageMode, SyncMode,
};
pub use locks::{
    IsolationLevel, LockKey, LockManager, LockMode, ReaderGate, ReaderGateGuard, SnapshotManager,
};
pub use replication::{ReplicationHook, WalArchiver, WalEntry, parse_stop_at_utc_ms};
pub use writer::{PendingWriteOp, ShardWriterHandle, WriteCoordinator, WriteParams};
pub use schema::{
    AliasTypeMeta, ColumnCatalogMeta, FullTextIndexMeta, IndexMeta, ModuleMeta, ParamCatalogMeta,
    SecurityPolicyMeta, TableMeta, TemporalMeta, TriggerMeta, create_alias_type,
    create_fulltext_catalog, create_fulltext_index_meta, create_synonym, create_table_type,
    drop_alias_type, drop_extended_property, drop_fulltext_catalog, drop_fulltext_index_meta,
    drop_module, drop_synonym, drop_table_type, drop_trigger, ensure_catalog_view,
    ensure_catalog_views, ensure_schema,
    find_active_rls_policies, find_alias_type, find_ddl_triggers, find_fulltext_index,
    find_module, find_synonym, find_table, find_table_type, find_temporal_meta,
    find_cascades, find_triggers_for_table, CascadeMeta, inline_catalog_view_sql,
    initialize_db_catalog, load_columns, load_table_indexes,
    physical_table_name, record_check_constraint, resolve_sql_type_alias, resolve_system_view,
    set_trigger_disabled, sync_configs_cache, sync_databases_cache, store_database_collation, stored_database_collation, DatabaseRow,
    sync_dm_hadr_replica_states_cache, sync_messages_cache,
    sync_server_role_members_cache, sync_server_principals_cache, sync_syslogins_cache, upsert_extended_property, upsert_module,
    upsert_module_parameters, upsert_temporal_meta, upsert_trigger, upsert_trigger_with_scope,
};

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::RwLock;
    use std::sync::Arc;

    #[test]
    fn instance_multi_db_and_collation_udfs() {
        let inst = Instance::in_memory().unwrap();
        inst.create_database("TestApp").unwrap();
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("TestApp", "sa")));
        let (canonical, conn) = inst.open_database_connection("testapp", rt).unwrap();
        assert_eq!(canonical, "TestApp");

        let len: i64 = conn
            .query_row("SELECT tsql_len('abc   ')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(len, 3);

        let eq: i64 = conn
            .query_row(
                "SELECT 'İlyas' = 'İLYAS  ' COLLATE SQL_Latin1_General_CP1_CI_AS",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(eq, 1);

        let dec_cmp: i64 = conn
            .query_row("SELECT tsql_dec_cmp('100.00', '20.00')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dec_cmp, 1);

        ensure_catalog_view(&conn, "__view_sys_databases").unwrap();
        let db_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM __view_sys_databases WHERE name = 'TestApp'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(db_count, 1);

        // Verify JSON, split, and SQLite 3.44+ GROUP_CONCAT ORDER BY syntax
        let jv: String = conn
            .query_row(r#"SELECT tsql_json_value('{"user":{"name":"ilyas"}}', '$.user.name')"#, [], |r| r.get(0))
            .unwrap();
        assert_eq!(jv, "ilyas");

        let split_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM json_each(tsql_split_json('a,b,c', ','))", [], |r| r.get(0))
            .unwrap();
        assert_eq!(split_cnt, 3);

        conn.execute_batch("CREATE TEMP TABLE gc_test (k TEXT); INSERT INTO gc_test VALUES ('b'), ('a'), ('c');").unwrap();
        let gc: String = conn
            .query_row("SELECT GROUP_CONCAT(k, ',' ORDER BY k DESC) FROM gc_test", [], |r| r.get(0))
            .unwrap();
        assert_eq!(gc, "c,b,a");

        let f1: String = conn
            .query_row("SELECT tsql_format('2020-05-10 00:00:00.000', '%d')", [], |r| r.get(0))
            .unwrap();
        assert!(!f1.is_empty());
        let f2: String = conn
            .query_row("SELECT tsql_format('2020-05-10 00:00:00.000', '100% yyyy-MM-dd')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(f2, "100 2020-05-10");

        // Database names containing '#' or '?' must not escape SQLite in-memory URI query params.
        inst.create_database("db#test?1").unwrap();
        let rt_special = Arc::new(RwLock::new(SessionRuntimeInfo::new("db#test?1", "sa")));
        let (c_name, c_conn) = inst.open_database_connection("db#test?1", rt_special).unwrap();
        assert_eq!(c_name, "db#test?1");
        assert_eq!(crate::mem_vfs::path_on_disk(&c_conn), None);
        assert!(!c_conn.path().unwrap().contains(['#', '?']));
    }

    #[test]
    fn runtime_slot_swap_retargets_udfs_and_null_notice() {
        let inst = Instance::in_memory().unwrap();
        let mut rt1 = SessionRuntimeInfo::new("master", "sa");
        rt1.spid = 101;
        let rt1 = Arc::new(RwLock::new(rt1));
        let slot = RuntimeSlot::new(Arc::clone(&rt1));
        let (_, conn) = inst
            .open_database_connection_with_slot("master", slot.clone())
            .unwrap();

        let spid1: i64 = conn
            .query_row("SELECT tsql_spid()", [], |r| r.get(0))
            .unwrap();
        assert_eq!(spid1, 101);

        let mut rt2 = SessionRuntimeInfo::new("master", "alice");
        rt2.spid = 202;
        let rt2 = Arc::new(RwLock::new(rt2));
        let prev = slot.swap(Arc::clone(&rt2));
        assert!(Arc::ptr_eq(&prev, &rt1));

        let spid2: i64 = conn
            .query_row("SELECT tsql_spid()", [], |r| r.get(0))
            .unwrap();
        assert_eq!(spid2, 202);
        let login2: String = conn
            .query_row("SELECT tsql_original_login()", [], |r| r.get(0))
            .unwrap();
        assert_eq!(login2, "alice");

        let _: Option<i64> = conn
            .query_row("SELECT tsql_null_seen()", [], |r| r.get(0))
            .unwrap();
        assert!(
            !rt1.read()
                .null_eliminated
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        assert!(
            rt2.read()
                .null_eliminated
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }
}
