pub mod aes_vfs;
pub mod applock;
pub mod broker;
pub mod cdc_ct;
pub mod fts;
pub mod functions;
pub mod hierarchy;
pub mod instance;
pub mod locks;
pub mod replication;
pub mod schema;
pub mod spatial;
pub mod tde;
pub mod tz;
pub mod writer;
pub mod xml;

pub use applock::{AppLockRegistry, LockOwner};
pub use broker::BrokerRegistry;
pub use cdc_ct::{
    cdc_disable_db, cdc_disable_table, cdc_enable_db, cdc_enable_table,
    cdc_set_retention_minutes, disable_table_change_tracking, enable_table_change_tracking,
    encode_lsn, lookup_cdc_capture_instance, prune_expired_retention,
    set_database_change_tracking, set_database_change_tracking_options,
};
pub use functions::{
    SequenceState, ServerPrincipalsSnapshot, SessionRuntimeInfo, parse_datetime_any,
    register_sqlite_extensions,
};
pub use instance::{
    DbCatalogCache, DbQueryStore, FileIoPolicy, Instance, LinkedServerClient, LinkedServerConfig,
    StorageConfig, StorageMode, SyncMode,
};
pub use locks::{IsolationLevel, LockKey, LockManager, LockMode, SnapshotManager};
pub use replication::{ReplicationHook, WalArchiver, WalEntry, parse_stop_at_utc_ms};
pub use writer::WriteCoordinator;
pub use schema::{
    AliasTypeMeta, ColumnCatalogMeta, FullTextIndexMeta, IndexMeta, ModuleMeta, ParamCatalogMeta,
    SecurityPolicyMeta, TableMeta, TemporalMeta, TriggerMeta, create_alias_type,
    create_fulltext_catalog, create_fulltext_index_meta, create_synonym, create_table_type,
    drop_alias_type, drop_extended_property, drop_fulltext_catalog, drop_fulltext_index_meta,
    drop_module, drop_synonym, drop_table_type, drop_trigger, ensure_schema,
    find_active_rls_policies, find_alias_type, find_ddl_triggers, find_fulltext_index,
    find_module, find_synonym, find_table, find_table_type, find_temporal_meta,
    find_triggers_for_table, initialize_db_catalog, load_columns, load_table_indexes,
    physical_table_name, record_check_constraint, resolve_sql_type_alias, resolve_system_view,
    set_temporal_enabled, set_trigger_disabled, sync_configs_cache, sync_databases_cache,
    sync_dm_hadr_replica_states_cache, sync_dm_tran_locks_cache, sync_messages_cache,
    sync_server_role_members_cache, sync_syslogins_cache, upsert_extended_property, upsert_module,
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
    }
}
