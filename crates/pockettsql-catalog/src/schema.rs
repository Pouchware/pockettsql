use chrono::Utc;
use pockettsql_types::{SqlError, SqlType};
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Debug, Clone)]
pub struct ModuleMeta {
    pub object_id: i64,
    pub schema_id: i64,
    pub schema_name: String,
    pub name: String,
    pub object_type: String,
    pub definition: String,
}

#[derive(Debug, Clone)]
pub struct TriggerMeta {
    pub object_id: i64,
    pub schema_name: String,
    pub name: String,
    pub parent_object_id: i64,
    pub on_insert: bool,
    pub on_update: bool,
    pub on_delete: bool,
    pub is_instead_of: bool,
    pub is_disabled: bool,
    pub parent_class: i32,
    pub ddl_events: Vec<String>,
    pub definition: String,
}

#[derive(Debug, Clone)]
pub struct ParamCatalogMeta {
    pub parameter_id: i32,
    pub name: String,
    pub system_type_id: i32,
    pub max_length: i16,
    pub precision: u8,
    pub scale: u8,
    pub is_output: bool,
    pub is_readonly: bool,
    pub has_default_value: bool,
}

#[derive(Debug, Clone)]
pub struct FullTextIndexMeta {
    pub object_id: i64,
    pub unique_index_id: i32,
    pub fulltext_catalog_id: i64,
    pub columns: Vec<String>,
    pub fts_table_name: String,
}

#[derive(Debug, Clone)]
pub struct TableMeta {
    pub object_id: i64,
    pub schema_id: i64,
    pub schema_name: String,
    pub table_name: String,
    pub physical_name: String,
    pub filegroup: String,
    pub columns: Vec<ColumnCatalogMeta>,
}

#[derive(Debug, Clone)]
pub struct IndexMeta {
    pub object_id: i64,
    pub index_id: i64,
    pub name: String,
    pub is_unique: bool,
    pub is_primary_key: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ColumnCatalogMeta {
    pub column_id: i32,
    pub name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
    pub is_identity: bool,
    pub identity_seed: i64,
    pub identity_increment: i64,
    pub is_primary_key: bool,
    pub is_computed: bool,
    pub default_expr: Option<String>,
    pub collation_name: Option<String>,
    pub masking_function: Option<String>,
}

pub fn physical_table_name(schema: &str, table: &str) -> String {
    format!("{}__{}", schema.to_ascii_lowercase(), table.to_ascii_lowercase())
}

pub fn initialize_db_catalog(conn: &Connection) -> Result<(), SqlError> {
    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|e| SqlError::internal(format!("Failed to begin catalog init: {e}")))?;
    let res = (|| -> Result<(), SqlError> {
        conn.execute_batch(
            r#"
        CREATE TABLE IF NOT EXISTS __sys_schemas (
            schema_id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS
        );
        INSERT OR IGNORE INTO __sys_schemas (schema_id, name) VALUES
            (1, 'dbo'),
            (3, 'INFORMATION_SCHEMA'),
            (4, 'sys');

        CREATE TABLE IF NOT EXISTS __sys_tables (
            object_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schema_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            physical_name TEXT NOT NULL UNIQUE,
            create_date TEXT NOT NULL,
            modify_date TEXT NOT NULL,
            is_user_table INTEGER NOT NULL DEFAULT 1,
            filegroup TEXT NOT NULL DEFAULT 'PRIMARY',
            UNIQUE(schema_id, name)
        );

        CREATE TABLE IF NOT EXISTS __sys_columns (
            object_id INTEGER NOT NULL,
            column_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            type_spec TEXT NOT NULL,
            system_type_id INTEGER NOT NULL,
            max_length INTEGER NOT NULL,
            precision INTEGER NOT NULL,
            scale INTEGER NOT NULL,
            is_nullable INTEGER NOT NULL,
            is_identity INTEGER NOT NULL DEFAULT 0,
            identity_seed INTEGER NOT NULL DEFAULT 1,
            identity_increment INTEGER NOT NULL DEFAULT 1,
            is_primary_key INTEGER NOT NULL DEFAULT 0,
            is_computed INTEGER NOT NULL DEFAULT 0,
            default_expr TEXT NULL,
            collation_name TEXT NULL,
            PRIMARY KEY (object_id, column_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_indexes (
            object_id INTEGER NOT NULL,
            index_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            is_unique INTEGER NOT NULL DEFAULT 0,
            is_primary_key INTEGER NOT NULL DEFAULT 0,
            is_unique_constraint INTEGER NOT NULL DEFAULT 0,
            has_filter INTEGER NOT NULL DEFAULT 0,
            filter_definition TEXT NULL,
            is_disabled INTEGER NOT NULL DEFAULT 0,
            columns_json TEXT NOT NULL,
            PRIMARY KEY (object_id, index_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_user_stats (
            object_id INTEGER NOT NULL,
            stats_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            columns_json TEXT NOT NULL,
            filter_definition TEXT NULL,
            PRIMARY KEY (object_id, stats_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_fks (
            object_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            parent_object_id INTEGER NOT NULL,
            referenced_object_id INTEGER NOT NULL,
            parent_columns TEXT NOT NULL,
            referenced_columns TEXT NOT NULL,
            delete_referential_action INTEGER NOT NULL DEFAULT 0,
            update_referential_action INTEGER NOT NULL DEFAULT 0,
            is_disabled INTEGER NOT NULL DEFAULT 0,
            is_not_trusted INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS __sys_types (
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            system_type_id INTEGER NOT NULL,
            user_type_id INTEGER NOT NULL PRIMARY KEY,
            max_length INTEGER NOT NULL,
            precision INTEGER NOT NULL,
            scale INTEGER NOT NULL,
            is_nullable INTEGER NOT NULL DEFAULT 1
        );

        CREATE TABLE IF NOT EXISTS __sys_databases_cache (
            database_id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            create_date TEXT NOT NULL,
            compatibility_level INTEGER NOT NULL DEFAULT 160
        );

        CREATE TABLE IF NOT EXISTS __sys_servers_cache (
            server_id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            product TEXT NOT NULL DEFAULT '',
            provider TEXT NOT NULL DEFAULT 'SQLNCLI',
            data_source TEXT NULL,
            catalog TEXT NULL,
            is_linked INTEGER NOT NULL DEFAULT 0,
            is_data_access_enabled INTEGER NOT NULL DEFAULT 1
        );

        CREATE TABLE IF NOT EXISTS __sys_messages_cache (
            message_id INTEGER PRIMARY KEY,
            language_id INTEGER NOT NULL DEFAULT 1033,
            severity INTEGER NOT NULL DEFAULT 16,
            is_event_logged INTEGER NOT NULL DEFAULT 0,
            text TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_configs_cache (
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

        CREATE TABLE IF NOT EXISTS __sys_syslogins_cache (
            principal_id INTEGER PRIMARY KEY,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            dbname TEXT NOT NULL DEFAULT 'master',
            create_date TEXT NOT NULL,
            sid BLOB NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_server_principals_cache (
            principal_id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            type TEXT NOT NULL DEFAULT 'S',
            type_desc TEXT NOT NULL DEFAULT 'SQL_LOGIN',
            is_disabled INTEGER NOT NULL DEFAULT 0,
            create_date TEXT NULL,
            modify_date TEXT NULL,
            default_database_name TEXT NOT NULL DEFAULT 'master',
            default_language_name TEXT NOT NULL DEFAULT 'us_english',
            is_fixed_role INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS __sys_server_role_members_cache (
            role_principal_id INTEGER NOT NULL,
            member_principal_id INTEGER NOT NULL,
            PRIMARY KEY (role_principal_id, member_principal_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_dm_tran_locks_cache (
            resource_type TEXT NOT NULL,
            resource_database_id INTEGER NOT NULL,
            resource_associated_entity_id INTEGER NOT NULL,
            resource_description TEXT NOT NULL DEFAULT '',
            request_mode TEXT NOT NULL,
            request_type TEXT NOT NULL DEFAULT 'LOCK',
            request_status TEXT NOT NULL DEFAULT 'GRANT',
            request_session_id INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_dm_hadr_replica_states_cache (
            database_id INTEGER PRIMARY KEY,
            is_local INTEGER NOT NULL DEFAULT 1,
            synchronization_state INTEGER NOT NULL DEFAULT 2,
            synchronization_state_desc TEXT NOT NULL DEFAULT 'SYNCHRONIZED',
            synchronization_health INTEGER NOT NULL DEFAULT 2,
            synchronization_health_desc TEXT NOT NULL DEFAULT 'HEALTHY',
            is_primary_replica INTEGER NOT NULL DEFAULT 1
        );

        CREATE TABLE IF NOT EXISTS __sys_modules (
            object_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schema_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            object_type TEXT NOT NULL,
            definition TEXT NOT NULL,
            create_date TEXT NOT NULL,
            modify_date TEXT NOT NULL,
            UNIQUE(schema_id, name)
        );
        INSERT OR IGNORE INTO sqlite_sequence (name, seq) VALUES ('__sys_modules', 1000000);

        CREATE TABLE IF NOT EXISTS __sys_index_columns (
            object_id INTEGER NOT NULL,
            index_id INTEGER NOT NULL,
            index_column_id INTEGER NOT NULL,
            column_id INTEGER NOT NULL,
            key_ordinal INTEGER NOT NULL,
            is_descending_key INTEGER NOT NULL DEFAULT 0,
            is_included_column INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (object_id, index_id, index_column_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_fk_columns (
            constraint_object_id INTEGER NOT NULL,
            constraint_column_id INTEGER NOT NULL,
            parent_object_id INTEGER NOT NULL,
            parent_column_id INTEGER NOT NULL,
            referenced_object_id INTEGER NOT NULL,
            referenced_column_id INTEGER NOT NULL,
            PRIMARY KEY (constraint_object_id, constraint_column_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_rowversion_seq (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            val INTEGER NOT NULL DEFAULT 0
        );
        INSERT OR IGNORE INTO __sys_rowversion_seq (id, val) VALUES (1, 0);

        CREATE TABLE IF NOT EXISTS __sys_triggers (
            object_id INTEGER PRIMARY KEY,
            parent_object_id INTEGER NOT NULL,
            on_insert INTEGER NOT NULL DEFAULT 0,
            on_update INTEGER NOT NULL DEFAULT 0,
            on_delete INTEGER NOT NULL DEFAULT 0,
            is_instead_of INTEGER NOT NULL DEFAULT 0,
            is_disabled INTEGER NOT NULL DEFAULT 0,
            parent_class INTEGER NOT NULL DEFAULT 1,
            ddl_events TEXT NOT NULL DEFAULT ''
        );

        CREATE TABLE IF NOT EXISTS __sys_sequences (
            object_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schema_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            current_value INTEGER NOT NULL,
            increment_by INTEGER NOT NULL DEFAULT 1,
            min_value INTEGER NULL,
            max_value INTEGER NULL,
            is_cycling INTEGER NOT NULL DEFAULT 0,
            has_started INTEGER NOT NULL DEFAULT 0,
            UNIQUE(schema_id, name)
        );
        INSERT OR IGNORE INTO sqlite_sequence (name, seq) VALUES ('__sys_sequences', 2000000);

        CREATE TABLE IF NOT EXISTS __sys_check_constraints (
            object_id INTEGER PRIMARY KEY AUTOINCREMENT,
            parent_object_id INTEGER NOT NULL,
            parent_column_id INTEGER NOT NULL DEFAULT 0,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            definition TEXT NOT NULL,
            is_disabled INTEGER NOT NULL DEFAULT 0,
            is_not_trusted INTEGER NOT NULL DEFAULT 0
        );
        INSERT OR IGNORE INTO sqlite_sequence (name, seq) VALUES ('__sys_check_constraints', 3000000);

        CREATE TABLE IF NOT EXISTS __sys_partition_functions (
            function_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            type_name TEXT NOT NULL,
            boundary_value_on_right INTEGER NOT NULL DEFAULT 0,
            fanout INTEGER NOT NULL DEFAULT 1
        );

        CREATE TABLE IF NOT EXISTS __sys_partition_range_values (
            function_id INTEGER NOT NULL,
            boundary_id INTEGER NOT NULL,
            value_num REAL NULL,
            value_text TEXT NOT NULL,
            PRIMARY KEY (function_id, boundary_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_partition_schemes (
            data_space_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            function_id INTEGER NOT NULL,
            filegroups_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_parameters (
            object_id INTEGER NOT NULL,
            parameter_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            system_type_id INTEGER NOT NULL,
            max_length INTEGER NOT NULL,
            precision INTEGER NOT NULL,
            scale INTEGER NOT NULL,
            is_output INTEGER NOT NULL DEFAULT 0,
            is_readonly INTEGER NOT NULL DEFAULT 0,
            has_default_value INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (object_id, parameter_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_table_types (
            type_table_object_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schema_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            columns_json TEXT NOT NULL,
            UNIQUE(schema_id, name)
        );
        INSERT OR IGNORE INTO sqlite_sequence (name, seq) VALUES ('__sys_table_types', 4000000);

        CREATE TABLE IF NOT EXISTS __sys_alias_types (
            user_type_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schema_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            system_type_id INTEGER NOT NULL,
            base_type TEXT NOT NULL,
            max_length INTEGER NOT NULL,
            precision INTEGER NOT NULL,
            scale INTEGER NOT NULL,
            is_nullable INTEGER NOT NULL DEFAULT 1,
            UNIQUE(schema_id, name)
        );
        INSERT OR IGNORE INTO sqlite_sequence (name, seq) VALUES ('__sys_alias_types', 256);

        CREATE TABLE IF NOT EXISTS __sys_synonyms (
            object_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schema_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            base_object_name TEXT NOT NULL,
            create_date TEXT NOT NULL,
            modify_date TEXT NOT NULL,
            UNIQUE(schema_id, name)
        );
        INSERT OR IGNORE INTO sqlite_sequence (name, seq) VALUES ('__sys_synonyms', 5000000);

        CREATE TABLE IF NOT EXISTS __sys_extended_properties (
            class INTEGER NOT NULL DEFAULT 0,
            class_desc TEXT NOT NULL DEFAULT 'DATABASE',
            major_id INTEGER NOT NULL DEFAULT 0,
            minor_id INTEGER NOT NULL DEFAULT 0,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            value TEXT NULL,
            PRIMARY KEY (class, major_id, minor_id, name)
        );

        CREATE TABLE IF NOT EXISTS __sys_fulltext_catalogs (
            fulltext_catalog_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            is_default INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS __sys_fulltext_indexes (
            object_id INTEGER PRIMARY KEY,
            unique_index_id INTEGER NOT NULL DEFAULT 1,
            fulltext_catalog_id INTEGER NOT NULL DEFAULT 1,
            columns_json TEXT NOT NULL,
            fts_table_name TEXT NOT NULL,
            is_enabled INTEGER NOT NULL DEFAULT 1
        );

        CREATE TABLE IF NOT EXISTS __sys_ct_state (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            enabled INTEGER NOT NULL DEFAULT 0,
            current_version INTEGER NOT NULL DEFAULT 0,
            min_valid_version INTEGER NOT NULL DEFAULT 0,
            retention_hours INTEGER NOT NULL DEFAULT 48
        );

        CREATE TABLE IF NOT EXISTS __sys_table_stats (
            object_id INTEGER PRIMARY KEY,
            row_count INTEGER NOT NULL,
            page_count INTEGER NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_column_stats (
            object_id INTEGER NOT NULL,
            column_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            null_frac REAL NOT NULL,
            ndv INTEGER NOT NULL,
            correlation REAL NOT NULL DEFAULT 0.0,
            min_val TEXT,
            max_val TEXT,
            mcv_json TEXT,
            histogram_json TEXT,
            PRIMARY KEY (object_id, column_name)
        );
        INSERT OR IGNORE INTO __sys_ct_state (id, enabled, current_version, min_valid_version) VALUES (1, 0, 0, 0);

        CREATE TABLE IF NOT EXISTS __sys_ct_tables (
            object_id INTEGER PRIMARY KEY,
            schema_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            table_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            track_columns_updated INTEGER NOT NULL DEFAULT 0,
            min_valid_version INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS __sys_ct_changes (
            change_seq INTEGER PRIMARY KEY AUTOINCREMENT,
            change_version INTEGER NOT NULL,
            object_id INTEGER NOT NULL,
            operation TEXT NOT NULL,
            pk_json TEXT NOT NULL,
            changed_cols TEXT NULL,
            creation_version INTEGER NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_cdc_state (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            enabled INTEGER NOT NULL DEFAULT 0,
            lsn_seq INTEGER NOT NULL DEFAULT 0
        );
        INSERT OR IGNORE INTO __sys_cdc_state (id, enabled, lsn_seq) VALUES (1, 0, 0);

        CREATE TABLE IF NOT EXISTS __sys_cdc_tables (
            capture_instance TEXT PRIMARY KEY COLLATE SQL_Latin1_General_CP1_CI_AS,
            source_object_id INTEGER NOT NULL,
            source_schema TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            source_table TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            role_name TEXT NOT NULL DEFAULT '',
            ct_table_phys TEXT NOT NULL,
            ct_object_id INTEGER NOT NULL,
            start_lsn BLOB NOT NULL,
            supports_net_changes INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS __sys_backup_meta (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            backup_ts_utc_ms INTEGER NOT NULL DEFAULT 0
        );
        INSERT OR IGNORE INTO __sys_backup_meta (id, backup_ts_utc_ms) VALUES (1, 0);

        CREATE TABLE IF NOT EXISTS __sys_master_keys (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            key_hash TEXT NOT NULL,
            create_date TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_certificates (
            certificate_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            subject TEXT NOT NULL,
            thumbprint BLOB NOT NULL,
            create_date TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_symmetric_keys (
            symmetric_key_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            key_guid BLOB NOT NULL,
            key_algorithm TEXT NOT NULL,
            key_length INTEGER NOT NULL,
            encryptor_cert TEXT NULL,
            key_material BLOB NOT NULL,
            create_date TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_asymmetric_keys (
            asymmetric_key_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            key_algorithm TEXT NOT NULL,
            key_length INTEGER NOT NULL,
            algorithm_desc TEXT NOT NULL,
            thumbprint BLOB NOT NULL,
            public_key BLOB NOT NULL,
            private_key BLOB NOT NULL,
            pvt_key_encryption_type TEXT NOT NULL,
            create_date TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_app_roles (
            principal_id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            password_hash TEXT NOT NULL,
            default_schema_name TEXT NULL,
            create_date TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_linked_logins_cache (
            server_id INTEGER NOT NULL,
            local_principal_id INTEGER NOT NULL DEFAULT 0,
            uses_self_credential INTEGER NOT NULL DEFAULT 0,
            remote_name TEXT NULL,
            modify_date TEXT NULL,
            PRIMARY KEY (server_id, local_principal_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_column_domains (
            object_id INTEGER NOT NULL,
            column_id INTEGER NOT NULL,
            domain_schema TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            domain_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            PRIMARY KEY (object_id, column_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_tde_keys (
            database_id INTEGER PRIMARY KEY,
            database_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            encryption_state INTEGER NOT NULL DEFAULT 1,
            key_algorithm TEXT NOT NULL DEFAULT 'AES',
            key_length INTEGER NOT NULL DEFAULT 256,
            encryptor_name TEXT NOT NULL,
            wrapped_dek BLOB NOT NULL,
            create_date TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_column_master_keys (
            column_master_key_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            key_store_provider_name TEXT NOT NULL,
            key_path TEXT NOT NULL,
            create_date TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_column_encryption_keys (
            column_encryption_key_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            create_date TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_column_encryption_key_values (
            column_encryption_key_id INTEGER NOT NULL,
            column_master_key_id INTEGER NOT NULL,
            encrypted_value BLOB NOT NULL,
            encryption_algorithm_name TEXT NOT NULL,
            PRIMARY KEY (column_encryption_key_id, column_master_key_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_service_message_types (
            message_type_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            validation TEXT NOT NULL DEFAULT 'NONE'
        );

        CREATE TABLE IF NOT EXISTS __sys_service_contracts (
            service_contract_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS
        );

        CREATE TABLE IF NOT EXISTS __sys_service_queues (
            object_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schema_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            physical_name TEXT NOT NULL UNIQUE,
            is_receive_enabled INTEGER NOT NULL DEFAULT 1,
            is_enqueue_enabled INTEGER NOT NULL DEFAULT 1,
            UNIQUE(schema_id, name)
        );
        INSERT OR IGNORE INTO sqlite_sequence (name, seq) VALUES ('__sys_service_queues', 6000000);

        CREATE TABLE IF NOT EXISTS __sys_services (
            service_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            service_queue_id INTEGER NOT NULL,
            contracts_json TEXT NOT NULL DEFAULT '[]'
        );

        CREATE TABLE IF NOT EXISTS __sys_broker_conversations (
            conversation_handle BLOB PRIMARY KEY,
            from_service TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            to_service TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            service_contract_name TEXT NOT NULL DEFAULT 'DEFAULT' COLLATE SQL_Latin1_General_CP1_CI_AS,
            state TEXT NOT NULL DEFAULT 'CO',
            next_seq INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS __sys_broker_messages (
            message_id INTEGER PRIMARY KEY AUTOINCREMENT,
            queue_object_id INTEGER NOT NULL,
            conversation_handle BLOB NOT NULL,
            message_type_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            message_body BLOB NULL,
            service_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            service_contract_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            message_sequence_number INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_time_zone_info (
            name TEXT PRIMARY KEY COLLATE SQL_Latin1_General_CP1_CI_AS,
            current_utc_offset TEXT NOT NULL,
            is_currently_dst INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS __sys_temporal_tables (
            object_id INTEGER PRIMARY KEY,
            start_col TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            end_col TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            history_object_id INTEGER NOT NULL,
            history_physical_name TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1
        );

        CREATE TABLE IF NOT EXISTS __sys_principals (
            principal_id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            type TEXT NOT NULL,
            type_desc TEXT NOT NULL,
            default_schema_name TEXT NULL DEFAULT 'dbo',
            create_date TEXT NOT NULL,
            is_fixed_role INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS __sys_role_members (
            role_principal_id INTEGER NOT NULL,
            member_principal_id INTEGER NOT NULL,
            PRIMARY KEY (role_principal_id, member_principal_id)
        );

        CREATE TABLE IF NOT EXISTS __sys_permissions (
            class_desc TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            major_id INTEGER NOT NULL,
            grantee_principal_id INTEGER NOT NULL,
            permission_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            state TEXT NOT NULL,
            PRIMARY KEY (class_desc, major_id, grantee_principal_id, permission_name)
        );

        CREATE TABLE IF NOT EXISTS __sys_security_policies (
            object_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schema_id INTEGER NOT NULL,
            name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            predicate_func TEXT NOT NULL,
            predicate_arg_col TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            target_object_id INTEGER NOT NULL,
            is_enabled INTEGER NOT NULL DEFAULT 1,
            UNIQUE(schema_id, name)
        );

        CREATE TABLE IF NOT EXISTS __sys_query_store_query_text (
            query_text_id INTEGER PRIMARY KEY AUTOINCREMENT,
            query_sql_text TEXT NOT NULL UNIQUE
        );

        CREATE TABLE IF NOT EXISTS __sys_query_store_query (
            query_id INTEGER PRIMARY KEY AUTOINCREMENT,
            query_text_id INTEGER NOT NULL,
            object_id INTEGER NOT NULL DEFAULT 0,
            count_compiles INTEGER NOT NULL DEFAULT 1,
            last_execution_time TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_query_store_plan (
            plan_id INTEGER PRIMARY KEY AUTOINCREMENT,
            query_id INTEGER NOT NULL,
            query_plan TEXT NOT NULL,
            is_forced_plan INTEGER NOT NULL DEFAULT 0,
            last_execution_time TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_query_store_runtime_stats (
            runtime_stats_id INTEGER PRIMARY KEY AUTOINCREMENT,
            plan_id INTEGER NOT NULL,
            count_executions INTEGER NOT NULL DEFAULT 1,
            avg_duration REAL NOT NULL DEFAULT 0,
            last_duration REAL NOT NULL DEFAULT 0,
            avg_logical_io_reads REAL NOT NULL DEFAULT 0,
            last_execution_time TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS __sys_cdc_lsn_time_mapping (
            lsn BLOB PRIMARY KEY,
            created_at_utc_ms INTEGER NOT NULL
        );
        "#,
        )
        .map_err(|e| SqlError::internal(format!("Failed to initialize catalog tables: {e}")))?;

        let _ = conn.execute(
            "ALTER TABLE __sys_triggers ADD COLUMN is_instead_of INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_columns ADD COLUMN masking_function TEXT NULL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_service_queues ADD COLUMN activation_status INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_service_queues ADD COLUMN activation_procedure TEXT NULL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_service_queues ADD COLUMN max_queue_readers INTEGER NOT NULL DEFAULT 1",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_databases_cache ADD COLUMN compatibility_level INTEGER NOT NULL DEFAULT 160",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_indexes ADD COLUMN is_unique_constraint INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_indexes ADD COLUMN has_filter INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_indexes ADD COLUMN filter_definition TEXT NULL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_indexes ADD COLUMN is_disabled INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_index_columns ADD COLUMN is_included_column INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_tables ADD COLUMN filegroup TEXT NOT NULL DEFAULT 'PRIMARY'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_columns ADD COLUMN encryption_type INTEGER NULL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_columns ADD COLUMN encryption_type_desc TEXT NULL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_columns ADD COLUMN encryption_algorithm_name TEXT NULL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_columns ADD COLUMN column_encryption_key_id INTEGER NULL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_principals ADD COLUMN login_name TEXT NULL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_ct_state ADD COLUMN retention_minutes INTEGER NOT NULL DEFAULT 2880",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_ct_state ADD COLUMN auto_cleanup INTEGER NOT NULL DEFAULT 1",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_ct_changes ADD COLUMN created_at_utc_ms INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_cdc_state ADD COLUMN retention_minutes INTEGER NOT NULL DEFAULT 4320",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_fks ADD COLUMN is_disabled INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_triggers ADD COLUMN is_disabled INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_triggers ADD COLUMN parent_class INTEGER NOT NULL DEFAULT 1",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_triggers ADD COLUMN ddl_events TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_fks ADD COLUMN is_not_trusted INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_check_constraints ADD COLUMN is_disabled INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_check_constraints ADD COLUMN is_not_trusted INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE __sys_parameters ADD COLUMN is_readonly INTEGER NOT NULL DEFAULT 0",
            [],
        );

        conn.execute_batch(
            r#"
        DROP VIEW IF EXISTS __view_sys_schemas;
        CREATE VIEW __view_sys_schemas AS
        SELECT name, schema_id, 1 AS principal_id FROM __sys_schemas;

        DROP VIEW IF EXISTS __view_sys_tables;
        CREATE VIEW __view_sys_tables AS
        SELECT
            t.name AS name,
            t.object_id AS object_id,
            t.schema_id AS schema_id,
            0 AS parent_object_id,
            ('U' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'USER_TABLE' AS type_desc,
            t.create_date AS create_date,
            t.modify_date AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_tables t
        WHERE t.is_user_table = 1;

        DROP VIEW IF EXISTS __view_sys_objects;
        CREATE VIEW __view_sys_objects AS
        SELECT
            t.name AS name,
            t.object_id AS object_id,
            t.schema_id AS schema_id,
            0 AS parent_object_id,
            ('U' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'USER_TABLE' AS type_desc,
            t.create_date AS create_date,
            t.modify_date AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_tables t
        UNION ALL
        SELECT
            m.name AS name,
            m.object_id AS object_id,
            m.schema_id AS schema_id,
            COALESCE(tr.parent_object_id, 0) AS parent_object_id,
            (CASE m.object_type
                WHEN 'P' THEN 'P'
                WHEN 'V' THEN 'V'
                WHEN 'IF' THEN 'IF'
                WHEN 'TF' THEN 'TF'
                WHEN 'TR' THEN 'TR'
                ELSE 'FN'
            END COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            CASE m.object_type
                WHEN 'P' THEN 'SQL_STORED_PROCEDURE'
                WHEN 'V' THEN 'VIEW'
                WHEN 'IF' THEN 'SQL_INLINE_TABLE_VALUED_FUNCTION'
                WHEN 'TF' THEN 'SQL_TABLE_VALUED_FUNCTION'
                WHEN 'TR' THEN 'SQL_TRIGGER'
                ELSE 'SQL_SCALAR_FUNCTION'
            END AS type_desc,
            m.create_date AS create_date,
            m.modify_date AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_modules m
        LEFT JOIN __sys_triggers tr ON tr.object_id = m.object_id
        UNION ALL
        SELECT
            cc.name AS name,
            cc.object_id AS object_id,
            t.schema_id AS schema_id,
            cc.parent_object_id AS parent_object_id,
            ('C' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'CHECK_CONSTRAINT' AS type_desc,
            t.create_date AS create_date,
            t.modify_date AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_check_constraints cc
        JOIN __sys_tables t ON t.object_id = cc.parent_object_id
        UNION ALL
        SELECT
            f.name AS name,
            f.object_id AS object_id,
            t.schema_id AS schema_id,
            f.parent_object_id AS parent_object_id,
            ('F' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'FOREIGN_KEY_CONSTRAINT' AS type_desc,
            t.create_date AS create_date,
            t.modify_date AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_fks f
        JOIN __sys_tables t ON t.object_id = f.parent_object_id
        UNION ALL
        SELECT
            i.name AS name,
            (1500000 + i.object_id * 100 + i.index_id) AS object_id,
            t.schema_id AS schema_id,
            i.object_id AS parent_object_id,
            ((CASE WHEN i.is_primary_key = 1 THEN 'PK' ELSE 'UQ' END) COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            CASE WHEN i.is_primary_key = 1 THEN 'PRIMARY_KEY_CONSTRAINT' ELSE 'UNIQUE_CONSTRAINT' END AS type_desc,
            t.create_date AS create_date,
            t.modify_date AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_indexes i
        JOIN __sys_tables t ON t.object_id = i.object_id
        WHERE i.is_primary_key = 1 OR i.is_unique = 1
        UNION ALL
        SELECT
            ('DF_' || t.name || '_' || c.name) AS name,
            (2000000 + c.object_id * 1000 + c.column_id) AS object_id,
            t.schema_id AS schema_id,
            c.object_id AS parent_object_id,
            ('D' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'DEFAULT_CONSTRAINT' AS type_desc,
            t.create_date AS create_date,
            t.modify_date AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_columns c
        JOIN __sys_tables t ON t.object_id = c.object_id
        WHERE c.default_expr IS NOT NULL
        UNION ALL
        SELECT
            s.name AS name,
            s.object_id AS object_id,
            s.schema_id AS schema_id,
            0 AS parent_object_id,
            ('SO' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'SEQUENCE_OBJECT' AS type_desc,
            '' AS create_date,
            '' AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_sequences s
        UNION ALL
        SELECT
            sy.name AS name,
            sy.object_id AS object_id,
            sy.schema_id AS schema_id,
            0 AS parent_object_id,
            ('SN' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'SYNONYM' AS type_desc,
            sy.create_date AS create_date,
            sy.modify_date AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_synonyms sy
        UNION ALL
        SELECT
            sq.name AS name,
            sq.object_id AS object_id,
            sq.schema_id AS schema_id,
            0 AS parent_object_id,
            ('SQ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'SERVICE_QUEUE' AS type_desc,
            '' AS create_date,
            '' AS modify_date,
            0 AS is_ms_shipped
        FROM __sys_service_queues sq;

        DROP VIEW IF EXISTS __view_sys_columns;
        CREATE VIEW __view_sys_columns AS
        SELECT
            c.object_id AS object_id,
            c.name AS name,
            c.column_id AS column_id,
            c.system_type_id AS system_type_id,
            c.system_type_id AS user_type_id,
            c.max_length AS max_length,
            c.precision AS precision,
            c.scale AS scale,
            c.collation_name AS collation_name,
            c.is_nullable AS is_nullable,
            c.is_identity AS is_identity,
            c.is_computed AS is_computed,
            CASE WHEN c.is_computed = 0 AND c.default_expr IS NOT NULL THEN (2000000 + c.object_id * 1000 + c.column_id) ELSE 0 END AS default_object_id,
            c.encryption_type AS encryption_type,
            c.encryption_type_desc AS encryption_type_desc,
            c.encryption_algorithm_name AS encryption_algorithm_name,
            c.column_encryption_key_id AS column_encryption_key_id
        FROM __sys_columns c;

        DROP VIEW IF EXISTS __view_sys_types;
        CREATE VIEW __view_sys_types AS
        SELECT name, system_type_id, user_type_id, schema_id, 1 AS principal_id,
               max_length, precision, scale,
               CASE WHEN system_type_id IN (175, 167, 239, 231, 35, 99) THEN 'SQL_Latin1_General_CP1_CI_AS' ELSE NULL END AS collation_name,
               is_nullable, 0 AS is_user_defined, 0 AS is_assembly_type,
               0 AS default_object_id, 0 AS rule_object_id, 0 AS is_table_type
        FROM (
            SELECT name, system_type_id, user_type_id, 4 AS schema_id, max_length, precision, scale, is_nullable
            FROM __sys_types
        )
        UNION ALL
        SELECT at.name AS name, at.system_type_id AS system_type_id, at.user_type_id AS user_type_id,
               at.schema_id AS schema_id, 1 AS principal_id,
               at.max_length AS max_length, at.precision AS precision, at.scale AS scale,
               CASE WHEN at.system_type_id IN (175, 167, 239, 231, 35, 99) THEN 'SQL_Latin1_General_CP1_CI_AS' ELSE NULL END AS collation_name,
               at.is_nullable AS is_nullable, 1 AS is_user_defined, 0 AS is_assembly_type,
               0 AS default_object_id, 0 AS rule_object_id, 0 AS is_table_type
        FROM __sys_alias_types at
        UNION ALL
        SELECT tt.name AS name, 243 AS system_type_id, tt.type_table_object_id AS user_type_id,
               tt.schema_id AS schema_id, 1 AS principal_id,
               -1 AS max_length, 0 AS precision, 0 AS scale,
               NULL AS collation_name,
               0 AS is_nullable, 1 AS is_user_defined, 0 AS is_assembly_type,
               0 AS default_object_id, 0 AS rule_object_id, 1 AS is_table_type
        FROM __sys_table_types tt;

        DROP VIEW IF EXISTS __view_sys_indexes;
        CREATE VIEW __view_sys_indexes AS
        SELECT object_id, name, index_id,
               CASE WHEN is_primary_key = 1 THEN 1 ELSE 2 END AS type,
               CASE WHEN is_primary_key = 1 THEN 'CLUSTERED' ELSE 'NONCLUSTERED' END AS type_desc,
               is_unique, is_primary_key,
               CASE WHEN is_unique = 1 AND is_primary_key = 0 THEN 1 ELSE 0 END AS is_unique_constraint,
               has_filter, filter_definition, is_disabled
        FROM __sys_indexes;

        DROP VIEW IF EXISTS __view_sys_stats;
        CREATE VIEW __view_sys_stats AS
        SELECT object_id, name, index_id AS stats_id,
               0 AS auto_created, 0 AS user_created, 0 AS no_recompute
        FROM __sys_indexes
        UNION ALL
        SELECT object_id, name, stats_id,
               0 AS auto_created, 1 AS user_created, 0 AS no_recompute
        FROM __sys_user_stats;

        DROP VIEW IF EXISTS __view_sys_foreign_keys;
        CREATE VIEW __view_sys_foreign_keys AS
        SELECT name, object_id, parent_object_id, referenced_object_id,
               delete_referential_action, update_referential_action,
               COALESCE((SELECT t.schema_id FROM __sys_tables t WHERE t.object_id = __sys_fks.parent_object_id LIMIT 1), 1) AS schema_id,
               is_disabled, is_not_trusted
        FROM __sys_fks;

        DROP VIEW IF EXISTS __view_sys_databases;
        CREATE VIEW __view_sys_databases AS
        SELECT name, database_id, create_date, 'SQL_Latin1_General_CP1_CI_AS' AS collation_name,
               compatibility_level, X'01' AS owner_sid,
               0 AS user_access, 'MULTI_USER' AS user_access_desc,
               0 AS is_read_only, 0 AS is_auto_close_on, 0 AS is_auto_shrink_on,
               0 AS state, 'ONLINE' AS state_desc,
               0 AS is_cleanly_shutdown, 0 AS is_supplemental_logging_enabled,
               0 AS snapshot_isolation_state, 'OFF' AS snapshot_isolation_state_desc,
               0 AS is_read_committed_snapshot_on,
               1 AS recovery_model, 'FULL' AS recovery_model_desc,
               2 AS page_verify_option, 'CHECKSUM' AS page_verify_option_desc,
               1 AS is_auto_create_stats_on, 0 AS is_auto_create_stats_incremental_on,
               1 AS is_auto_update_stats_on, 0 AS is_auto_update_stats_async_on,
               0 AS is_ansi_null_default_on, 0 AS is_ansi_nulls_on,
               0 AS is_ansi_padding_on, 0 AS is_ansi_warnings_on,
               0 AS is_arithabort_on, 0 AS is_concat_null_yields_null_on,
               0 AS is_numeric_roundabort_on, 0 AS is_quoted_identifier_on,
               0 AS is_recursive_triggers_on, 0 AS is_cursor_close_on_commit_on,
               0 AS is_local_cursor_default, 0 AS is_fulltext_enabled,
               0 AS is_trustworthy_on, 0 AS is_db_chaining_on,
               0 AS is_parameterization_forced, 0 AS is_master_key_encrypted_by_server,
               0 AS is_query_store_on, 0 AS is_published, 0 AS is_subscribed,
               0 AS is_merge_published, 0 AS is_distributor, 0 AS is_sync_with_backup,
               NULL AS service_broker_guid, 0 AS is_broker_enabled,
               0 AS log_reuse_wait, 'NOTHING' AS log_reuse_wait_desc,
               0 AS is_date_correlation_on, 0 AS is_cdc_enabled,
               0 AS is_encrypted, 0 AS is_honor_broker_priority_on,
               NULL AS replica_id, NULL AS group_database_id, NULL AS resource_pool_id,
               1033 AS default_language_lcid, 'us_english' AS default_language_name,
               1033 AS default_fulltext_language_lcid, 'English' AS default_fulltext_language_name,
               1 AS is_nested_triggers_on, 0 AS is_transform_noise_words_on,
               2049 AS two_digit_year_cutoff,
               0 AS containment, 'NONE' AS containment_desc,
               60 AS target_recovery_time_in_seconds,
               0 AS delayed_durability, 'DISABLED' AS delayed_durability_desc,
               0 AS is_memory_optimized_elevate_to_snapshot_on,
               0 AS is_federation_member, 0 AS is_remote_data_archive_enabled,
               0 AS is_mixed_page_allocation_on, 1 AS is_temporal_history_retention_enabled,
               0 AS catalog_collation_type, 'DATABASE_DEFAULT' AS catalog_collation_type_desc,
               name AS physical_database_name,
               0 AS is_result_set_caching_on, 0 AS is_accelerated_database_recovery_on,
               0 AS is_tempdb_spill_to_remote_store, 0 AS is_stale_page_detection_on,
               0 AS is_memory_optimized_enabled, 0 AS is_ledger_on
        FROM __sys_databases_cache;

        DROP VIEW IF EXISTS __view_sys_syslanguages;
        CREATE VIEW __view_sys_syslanguages AS
        SELECT 0 AS langid, 'mdy' AS dateformat, 7 AS datefirst, 0 AS upgrade, 'us_english' AS name, 'English' AS alias, 'January,February,March,April,May,June,July,August,September,October,November,December' AS months, 'Jan,Feb,Mar,Apr,May,Jun,Jul,Aug,Sep,Oct,Nov,Dec' AS shortmonths, 'Monday,Tuesday,Wednesday,Thursday,Friday,Saturday,Sunday' AS days, 1033 AS lcid, 1033 AS msglangid
        UNION ALL SELECT 1, 'dmy', 1, 0, 'Deutsch', 'German', 'Januar,Februar,März,April,Mai,Juni,Juli,August,September,Oktober,November,Dezember', 'Jan,Feb,Mrz,Apr,Mai,Jun,Jul,Aug,Sep,Okt,Nov,Dez', 'Montag,Dienstag,Mittwoch,Donnerstag,Freitag,Samstag,Sonntag', 1031, 1031
        UNION ALL SELECT 2, 'dmy', 1, 0, 'Français', 'French', 'janvier,février,mars,avril,mai,juin,juillet,août,septembre,octobre,novembre,décembre', 'janv,févr,mars,avr,mai,juin,juil,août,sept,oct,nov,déc', 'lundi,mardi,mercredi,jeudi,vendredi,samedi,dimanche', 1036, 1036
        UNION ALL SELECT 3, 'ymd', 1, 0, '日本語', 'Japanese', '1月,2月,3月,4月,5月,6月,7月,8月,9月,10月,11月,12月', '1,2,3,4,5,6,7,8,9,10,11,12', '月曜日,火曜日,水曜日,木曜日,金曜日,土曜日,日曜日', 1041, 1041
        UNION ALL SELECT 4, 'dmy', 1, 0, 'Dansk', 'Danish', 'januar,februar,marts,april,maj,juni,juli,august,september,oktober,november,december', 'jan,feb,mar,apr,maj,jun,jul,aug,sep,okt,nov,dec', 'mandag,tirsdag,onsdag,torsdag,fredag,lørdag,søndag', 1030, 1030
        UNION ALL SELECT 5, 'dmy', 1, 0, 'Español', 'Spanish', 'enero,febrero,marzo,abril,mayo,junio,julio,agosto,septiembre,octubre,noviembre,diciembre', 'ene,feb,mar,abr,may,jun,jul,ago,sep,oct,nov,dic', 'lunes,martes,miércoles,jueves,viernes,sábado,domingo', 3082, 3082
        UNION ALL SELECT 6, 'dmy', 1, 0, 'Italiano', 'Italian', 'gennaio,febbraio,marzo,aprile,maggio,giugno,luglio,agosto,settembre,ottobre,novembre,dicembre', 'gen,feb,mar,apr,mag,giu,lug,ago,set,ott,nov,dic', 'lunedì,martedì,mercoledì,giovedì,venerdì,sabato,domenica', 1040, 1040
        UNION ALL SELECT 7, 'dmy', 1, 0, 'Nederlands', 'Dutch', 'januari,februari,maart,april,mei,juni,juli,augustus,september,oktober,november,december', 'jan,feb,mrt,apr,mei,jun,jul,aug,sep,okt,nov,dec', 'maandag,dinsdag,woensdag,donderdag,vrijdag,zaterdag,zondag', 1043, 1043
        UNION ALL SELECT 12, 'dmy', 1, 0, 'русский', 'Russian', 'Январь,Февраль,Март,Апрель,Май,Июнь,Июль,Август,Сентябрь,Октябрь,Ноябрь,Декабрь', 'Янв,Фев,Мар,Апр,Май,Июн,Июл,Авг,Сен,Окт,Ноя,Дек', 'понедельник,вторник,среда,четверг,пятница,суббота,воскресенье', 1049, 1049
        UNION ALL SELECT 23, 'dmy', 1, 0, 'British', 'British English', 'January,February,March,April,May,June,July,August,September,October,November,December', 'Jan,Feb,Mar,Apr,May,Jun,Jul,Aug,Sep,Oct,Nov,Dec', 'Monday,Tuesday,Wednesday,Thursday,Friday,Saturday,Sunday', 2057, 1033
        UNION ALL SELECT 27, 'dmy', 7, 0, 'Português (Brasil)', 'Brazilian', 'janeiro,fevereiro,março,abril,maio,junho,julho,agosto,setembro,outubro,novembro,dezembro', 'jan,fev,mar,abr,mai,jun,jul,ago,set,out,nov,dez', 'segunda-feira,terça-feira,quarta-feira,quinta-feira,sexta-feira,sábado,domingo', 1046, 1046
        UNION ALL SELECT 30, 'ymd', 7, 0, '简体中文', 'Simplified Chinese', '01,02,03,04,05,06,07,08,09,10,11,12', '01,02,03,04,05,06,07,08,09,10,11,12', '星期一,星期二,星期三,星期四,星期五,星期六,星期日', 2052, 2052
        UNION ALL SELECT 32, 'dmy', 1, 0, 'Türkçe', 'Turkish', 'Ocak,Şubat,Mart,Nisan,Mayıs,Haziran,Temmuz,Ağustos,Eylül,Ekim,Kasım,Aralık', 'Oca,Şub,Mar,Nis,May,Haz,Tem,Ağu,Eyl,Eki,Kas,Ara', 'Pazartesi,Salı,Çarşamba,Perşembe,Cuma,Cumartesi,Pazar', 1055, 1055;

        DROP VIEW IF EXISTS __view_info_schemata;
        CREATE VIEW __view_info_schemata AS
        SELECT tsql_db_name() AS CATALOG_NAME,
               name AS SCHEMA_NAME,
               'dbo' AS SCHEMA_OWNER,
               CAST(NULL AS TEXT) AS DEFAULT_CHARACTER_SET_CATALOG,
               CAST(NULL AS TEXT) AS DEFAULT_CHARACTER_SET_SCHEMA,
               CAST(NULL AS TEXT) AS DEFAULT_CHARACTER_SET_NAME
        FROM __sys_schemas;

        DROP VIEW IF EXISTS __view_info_tables;
        CREATE VIEW __view_info_tables AS
        SELECT
            tsql_db_name() AS TABLE_CATALOG,
            s.name AS TABLE_SCHEMA,
            t.name AS TABLE_NAME,
            'BASE TABLE' AS TABLE_TYPE
        FROM __sys_tables t
        JOIN __sys_schemas s ON s.schema_id = t.schema_id
        WHERE t.is_user_table = 1
        UNION ALL
        SELECT
            tsql_db_name() AS TABLE_CATALOG,
            s.name AS TABLE_SCHEMA,
            m.name AS TABLE_NAME,
            'VIEW' AS TABLE_TYPE
        FROM __sys_modules m
        JOIN __sys_schemas s ON s.schema_id = m.schema_id
        WHERE m.object_type = 'V';

        DROP VIEW IF EXISTS __view_info_columns;
        CREATE VIEW __view_info_columns AS
        SELECT
            tsql_db_name() AS TABLE_CATALOG,
            s.name AS TABLE_SCHEMA,
            t.name AS TABLE_NAME,
            c.name AS COLUMN_NAME,
            c.column_id AS ORDINAL_POSITION,
            c.default_expr AS COLUMN_DEFAULT,
            CASE WHEN c.is_nullable = 1 THEN 'YES' ELSE 'NO' END AS IS_NULLABLE,
            CASE c.system_type_id
                WHEN 56 THEN 'int'
                WHEN 127 THEN 'bigint'
                WHEN 52 THEN 'smallint'
                WHEN 48 THEN 'tinyint'
                WHEN 104 THEN 'bit'
                WHEN 106 THEN 'decimal'
                WHEN 108 THEN 'numeric'
                WHEN 60 THEN 'money'
                WHEN 122 THEN 'smallmoney'
                WHEN 62 THEN 'float'
                WHEN 59 THEN 'real'
                WHEN 231 THEN 'nvarchar'
                WHEN 167 THEN 'varchar'
                WHEN 239 THEN 'nchar'
                WHEN 175 THEN 'char'
                WHEN 35 THEN 'text'
                WHEN 99 THEN 'ntext'
                WHEN 36 THEN 'uniqueidentifier'
                WHEN 40 THEN 'date'
                WHEN 41 THEN 'time'
                WHEN 58 THEN 'smalldatetime'
                WHEN 61 THEN 'datetime'
                WHEN 42 THEN 'datetime2'
                WHEN 43 THEN 'datetimeoffset'
                WHEN 165 THEN 'varbinary'
                WHEN 173 THEN 'binary'
                WHEN 34 THEN 'image'
                WHEN 189 THEN 'timestamp'
                WHEN 241 THEN 'xml'
                ELSE 'sql_variant'
            END AS DATA_TYPE,
            CASE
                WHEN c.system_type_id IN (167, 175, 165, 173) THEN c.max_length
                WHEN c.system_type_id IN (231, 239) THEN
                    CASE WHEN c.max_length = -1 THEN -1 ELSE c.max_length / 2 END
                WHEN c.system_type_id IN (35, 34) THEN 2147483647
                WHEN c.system_type_id = 99 THEN 1073741823
                WHEN c.system_type_id = 241 THEN -1
                ELSE NULL
            END AS CHARACTER_MAXIMUM_LENGTH,
            CASE
                WHEN c.system_type_id IN (167, 175, 165, 173, 231, 239) THEN c.max_length
                WHEN c.system_type_id IN (35, 34) THEN 2147483647
                WHEN c.system_type_id = 99 THEN 2147483646
                WHEN c.system_type_id = 241 THEN -1
                ELSE NULL
            END AS CHARACTER_OCTET_LENGTH,
            CASE
                WHEN c.system_type_id IN (106, 108) THEN c.precision
                WHEN c.system_type_id = 48 THEN 3
                WHEN c.system_type_id = 52 THEN 5
                WHEN c.system_type_id = 56 THEN 10
                WHEN c.system_type_id = 127 THEN 19
                WHEN c.system_type_id = 60 THEN 19
                WHEN c.system_type_id = 122 THEN 10
                WHEN c.system_type_id = 62 THEN 53
                WHEN c.system_type_id = 59 THEN 24
                ELSE NULL
            END AS NUMERIC_PRECISION,
            CASE
                WHEN c.system_type_id IN (48, 52, 56, 127, 106, 108, 60, 122) THEN 10
                WHEN c.system_type_id IN (59, 62) THEN 2
                ELSE NULL
            END AS NUMERIC_PRECISION_RADIX,
            CASE
                WHEN c.system_type_id IN (106, 108) THEN c.scale
                WHEN c.system_type_id IN (48, 52, 56, 127) THEN 0
                WHEN c.system_type_id IN (60, 122) THEN 4
                ELSE NULL
            END AS NUMERIC_SCALE,
            CASE
                WHEN c.system_type_id IN (41, 42, 43) THEN c.scale
                WHEN c.system_type_id = 61 THEN 3
                WHEN c.system_type_id IN (40, 58) THEN 0
                ELSE NULL
            END AS DATETIME_PRECISION,
            NULL AS CHARACTER_SET_CATALOG,
            NULL AS CHARACTER_SET_SCHEMA,
            CASE
                WHEN c.system_type_id IN (231, 239, 99) THEN 'UNICODE'
                WHEN c.system_type_id IN (167, 175, 35) THEN 'iso_1'
                ELSE NULL
            END AS CHARACTER_SET_NAME,
            NULL AS COLLATION_CATALOG,
            NULL AS COLLATION_SCHEMA,
            CASE
                WHEN c.system_type_id IN (35, 99, 167, 175, 231, 239)
                    THEN COALESCE(c.collation_name, 'SQL_Latin1_General_CP1_CI_AS')
                ELSE NULL
            END AS COLLATION_NAME,
            NULL AS DOMAIN_CATALOG,
            NULL AS DOMAIN_SCHEMA,
            NULL AS DOMAIN_NAME
        FROM __sys_columns c
        JOIN __sys_tables t ON t.object_id = c.object_id
        JOIN __sys_schemas s ON s.schema_id = t.schema_id;

        DROP VIEW IF EXISTS __view_sys_index_columns;
        CREATE VIEW __view_sys_index_columns AS
        SELECT object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key,
               is_included_column
        FROM __sys_index_columns;

        DROP VIEW IF EXISTS __view_sys_foreign_key_columns;
        CREATE VIEW __view_sys_foreign_key_columns AS
        SELECT constraint_object_id, constraint_column_id, parent_object_id, parent_column_id,
               referenced_object_id, referenced_column_id
        FROM __sys_fk_columns;

        DROP VIEW IF EXISTS __view_sys_default_constraints;
        CREATE VIEW __view_sys_default_constraints AS
        SELECT
            ('DF_' || t.name || '_' || c.name) AS name,
            (2000000 + c.object_id * 1000 + c.column_id) AS object_id,
            t.schema_id AS schema_id,
            c.object_id AS parent_object_id,
            c.column_id AS parent_column_id,
            c.default_expr AS definition
        FROM __sys_columns c
        JOIN __sys_tables t ON t.object_id = c.object_id
        WHERE c.is_computed = 0 AND c.default_expr IS NOT NULL;

        DROP VIEW IF EXISTS __view_sys_procedures;
        CREATE VIEW __view_sys_procedures AS
        SELECT m.name AS name, m.object_id AS object_id, m.schema_id AS schema_id,
               0 AS parent_object_id, ('P' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type, 'SQL_STORED_PROCEDURE' AS type_desc,
               m.create_date AS create_date, m.modify_date AS modify_date,
               0 AS is_ms_shipped
        FROM __sys_modules m WHERE m.object_type = 'P';

        DROP VIEW IF EXISTS __view_sys_views;
        CREATE VIEW __view_sys_views AS
        SELECT m.name AS name, m.object_id AS object_id, m.schema_id AS schema_id,
               0 AS parent_object_id, NULL AS principal_id,
               ('V' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type, 'VIEW' AS type_desc,
               m.create_date AS create_date, m.modify_date AS modify_date,
               0 AS is_ms_shipped, 0 AS is_published, 0 AS is_schema_published,
               0 AS is_replicated, 0 AS has_replication_filter, 0 AS has_opaque_metadata,
               0 AS has_unchecked_assembly_data,
               CASE WHEN UPPER(COALESCE(m.definition, '')) LIKE '%WITH CHECK OPTION%' THEN 1 ELSE 0 END AS with_check_option,
               0 AS is_date_correlation_view, 0 AS is_tracked_by_cdc, 0 AS has_snapshot,
               0 AS ledger_view_type, 'NON_LEDGER_VIEW' AS ledger_view_type_desc, 0 AS is_dropped_ledger_view
        FROM __sys_modules m WHERE m.object_type = 'V';

        DROP VIEW IF EXISTS __view_sys_sequences;
        CREATE VIEW __view_sys_sequences AS
        SELECT
            s.name AS name,
            s.object_id AS object_id,
            s.schema_id AS schema_id,
            0 AS parent_object_id,
            ('SO' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'SEQUENCE_OBJECT' AS type_desc,
            s.current_value AS start_value,
            s.increment_by AS increment,
            s.min_value AS minimum_value,
            s.max_value AS maximum_value,
            s.is_cycling AS is_cycling,
            s.current_value AS current_value
        FROM __sys_sequences s;

        DROP VIEW IF EXISTS __view_sys_sql_modules;
        CREATE VIEW __view_sys_sql_modules AS
        SELECT object_id,
               definition,
               1 AS uses_ansi_nulls,
               1 AS uses_quoted_identifier,
               0 AS is_schema_bound,
               0 AS uses_database_collation,
               0 AS is_recompiled,
               0 AS null_on_null_input,
               NULL AS execute_as_principal_id,
               0 AS uses_native_compilation,
               0 AS inline_type,
               0 AS is_inlineable
        FROM __sys_modules;

        DROP VIEW IF EXISTS __view_sys_syscomments;
        CREATE VIEW __view_sys_syscomments AS
        SELECT
            m.object_id AS id,
            1 AS number,
            1 AS colid,
            0 AS status,
            NULL AS ctext,
            2 AS texttype,
            0 AS language,
            0 AS encrypted,
            0 AS compressed,
            m.definition AS text
        FROM __sys_modules m;

        DROP VIEW IF EXISTS __view_sys_sysobjects;
        CREATE VIEW __view_sys_sysobjects AS
        SELECT
            o.name AS name,
            o.object_id AS id,
            o.type AS xtype,
            o.schema_id AS uid,
            0 AS info,
            0 AS status,
            0 AS base_schema_ver,
            0 AS replinfo,
            o.parent_object_id AS parent_obj,
            o.create_date AS crdate,
            0 AS ftcatid,
            0 AS schema_ver,
            0 AS stats_schema_ver,
            o.type AS type,
            0 AS userstat,
            0 AS sysstat,
            0 AS indexdel,
            o.create_date AS refdate,
            0 AS version,
            0 AS deltrig,
            0 AS instrig,
            0 AS updtrig,
            0 AS seltrig,
            0 AS category,
            0 AS cache
        FROM __view_sys_objects o;

        DROP VIEW IF EXISTS __view_sys_database_principals;
        CREATE VIEW __view_sys_database_principals AS
        SELECT name, principal_id, type, type_desc, default_schema_name, create_date, is_fixed_role,
               tsql_suser_sid(COALESCE(login_name, CASE WHEN lower(name) = 'dbo' THEN 'sa' ELSE name END)) AS sid
        FROM __sys_principals;

        DROP VIEW IF EXISTS __view_sys_database_role_members;
        CREATE VIEW __view_sys_database_role_members AS
        SELECT role_principal_id, member_principal_id FROM __sys_role_members;

        DROP VIEW IF EXISTS __view_sys_database_permissions;
        CREATE VIEW __view_sys_database_permissions AS
        SELECT class_desc, major_id, grantee_principal_id, permission_name, state
        FROM __sys_permissions;

        DROP VIEW IF EXISTS __view_sys_security_policies;
        CREATE VIEW __view_sys_security_policies AS
        SELECT name, object_id, schema_id, is_enabled FROM __sys_security_policies;

        DROP VIEW IF EXISTS __view_sys_security_predicates;
        CREATE VIEW __view_sys_security_predicates AS
        SELECT object_id, 1 AS security_predicate_id, target_object_id,
               predicate_func AS predicate_definition, 0 AS predicate_type,
               'FILTER' AS predicate_type_desc
        FROM __sys_security_policies;

        DROP VIEW IF EXISTS __view_sys_masked_columns;
        CREATE VIEW __view_sys_masked_columns AS
        SELECT object_id, column_id, name, 1 AS is_masked, masking_function
        FROM __sys_columns
        WHERE masking_function IS NOT NULL;

        DROP VIEW IF EXISTS __view_sys_configurations;
        CREATE VIEW __view_sys_configurations AS
        SELECT 101 AS configuration_id, 'recovery interval (min)' AS name, 0 AS value,
               0 AS minimum, 32767 AS maximum, 0 AS value_in_use,
               'Maximum recovery interval in minutes' AS description,
               1 AS is_dynamic, 1 AS is_advanced
        UNION ALL
        SELECT 1543, 'max server memory (MB)', 2147483647,
               128, 2147483647, 2147483647,
               'Maximum size of server memory (MB)',
               1, 1;

        DROP VIEW IF EXISTS __view_sys_filegroups;
        CREATE VIEW __view_sys_filegroups AS
        SELECT 'PRIMARY' AS name, 1 AS data_space_id, 'FG' AS type, 'ROWS_FILEGROUP' AS type_desc, 1 AS is_default
        UNION ALL
        SELECT fg_name, 1 + ROW_NUMBER() OVER (ORDER BY LOWER(fg_name)) AS data_space_id, 'FG' AS type, 'ROWS_FILEGROUP' AS type_desc, 0 AS is_default
        FROM (SELECT DISTINCT filegroup AS fg_name FROM __sys_tables WHERE LOWER(filegroup) != 'primary');

        DROP VIEW IF EXISTS __view_sys_sql_logins;
        CREATE VIEW __view_sys_sql_logins AS
        SELECT 'sa' AS name, 1 AS principal_id, 0 AS is_disabled, 'master' AS default_database_name;

        DROP VIEW IF EXISTS __view_info_table_constraints;
        CREATE VIEW __view_info_table_constraints AS
        SELECT
            tsql_db_name() AS CONSTRAINT_CATALOG,
            s.name AS CONSTRAINT_SCHEMA,
            i.name AS CONSTRAINT_NAME,
            tsql_db_name() AS TABLE_CATALOG,
            s.name AS TABLE_SCHEMA,
            t.name AS TABLE_NAME,
            CASE WHEN i.is_primary_key = 1 THEN 'PRIMARY KEY' ELSE 'UNIQUE' END AS CONSTRAINT_TYPE,
            'NO' AS IS_DEFERRABLE,
            'NO' AS INITIALLY_DEFERRED
        FROM __sys_indexes i
        JOIN __sys_tables t ON t.object_id = i.object_id
        JOIN __sys_schemas s ON s.schema_id = t.schema_id
        WHERE i.is_primary_key = 1 OR i.is_unique = 1
        UNION ALL
        SELECT
            tsql_db_name() AS CONSTRAINT_CATALOG,
            s.name AS CONSTRAINT_SCHEMA,
            f.name AS CONSTRAINT_NAME,
            tsql_db_name() AS TABLE_CATALOG,
            s.name AS TABLE_SCHEMA,
            t.name AS TABLE_NAME,
            'FOREIGN KEY' AS CONSTRAINT_TYPE,
            'NO' AS IS_DEFERRABLE,
            'NO' AS INITIALLY_DEFERRED
        FROM __sys_fks f
        JOIN __sys_tables t ON t.object_id = f.parent_object_id
        JOIN __sys_schemas s ON s.schema_id = t.schema_id;

        DROP VIEW IF EXISTS __view_info_key_column_usage;
        CREATE VIEW __view_info_key_column_usage AS
        SELECT
            tsql_db_name() AS CONSTRAINT_CATALOG,
            s.name AS CONSTRAINT_SCHEMA,
            i.name AS CONSTRAINT_NAME,
            tsql_db_name() AS TABLE_CATALOG,
            s.name AS TABLE_SCHEMA,
            t.name AS TABLE_NAME,
            c.name AS COLUMN_NAME,
            ic.key_ordinal AS ORDINAL_POSITION
        FROM __sys_index_columns ic
        JOIN __sys_indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id
        JOIN __sys_tables t ON t.object_id = ic.object_id
        JOIN __sys_schemas s ON s.schema_id = t.schema_id
        JOIN __sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
        WHERE i.is_primary_key = 1 OR i.is_unique = 1
        UNION ALL
        SELECT
            tsql_db_name() AS CONSTRAINT_CATALOG,
            s.name AS CONSTRAINT_SCHEMA,
            f.name AS CONSTRAINT_NAME,
            tsql_db_name() AS TABLE_CATALOG,
            s.name AS TABLE_SCHEMA,
            t.name AS TABLE_NAME,
            c.name AS COLUMN_NAME,
            fc.constraint_column_id AS ORDINAL_POSITION
        FROM __sys_fk_columns fc
        JOIN __sys_fks f ON f.object_id = fc.constraint_object_id
        JOIN __sys_tables t ON t.object_id = fc.parent_object_id
        JOIN __sys_schemas s ON s.schema_id = t.schema_id
        JOIN __sys_columns c ON c.object_id = fc.parent_object_id AND c.column_id = fc.parent_column_id;

        DROP VIEW IF EXISTS __view_info_constraint_column_usage;
        CREATE VIEW __view_info_constraint_column_usage AS
        SELECT TABLE_CATALOG, TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME,
               CONSTRAINT_CATALOG, CONSTRAINT_SCHEMA, CONSTRAINT_NAME
        FROM __view_info_key_column_usage;

        DROP VIEW IF EXISTS __view_info_routines;
        CREATE VIEW __view_info_routines AS
        SELECT
            tsql_db_name() AS SPECIFIC_CATALOG,
            s.name AS SPECIFIC_SCHEMA,
            m.name AS SPECIFIC_NAME,
            tsql_db_name() AS ROUTINE_CATALOG,
            s.name AS ROUTINE_SCHEMA,
            m.name AS ROUTINE_NAME,
            CASE WHEN m.object_type = 'P' THEN 'PROCEDURE' ELSE 'FUNCTION' END AS ROUTINE_TYPE,
            m.definition AS ROUTINE_DEFINITION,
            m.create_date AS CREATED,
            m.modify_date AS LAST_ALTERED
        FROM __sys_modules m
        JOIN __sys_schemas s ON s.schema_id = m.schema_id
        WHERE m.object_type IN ('P', 'FN', 'IF', 'TF');

        DROP VIEW IF EXISTS __view_info_views;
        CREATE VIEW __view_info_views AS
        SELECT
            tsql_db_name() AS TABLE_CATALOG,
            s.name AS TABLE_SCHEMA,
            m.name AS TABLE_NAME,
            m.definition AS VIEW_DEFINITION,
            'NONE' AS CHECK_OPTION,
            'NO' AS IS_UPDATABLE
        FROM __sys_modules m
        JOIN __sys_schemas s ON s.schema_id = m.schema_id
        WHERE m.object_type = 'V';

        DROP VIEW IF EXISTS __view_info_referential_constraints;
        CREATE VIEW __view_info_referential_constraints AS
        SELECT
            tsql_db_name() AS CONSTRAINT_CATALOG,
            sp.name AS CONSTRAINT_SCHEMA,
            f.name AS CONSTRAINT_NAME,
            tsql_db_name() AS UNIQUE_CONSTRAINT_CATALOG,
            sr.name AS UNIQUE_CONSTRAINT_SCHEMA,
            COALESCE(ri.name, 'PK_' || tr.name) AS UNIQUE_CONSTRAINT_NAME,
            'SIMPLE' AS MATCH_OPTION,
            CASE f.update_referential_action WHEN 1 THEN 'CASCADE' WHEN 2 THEN 'SET NULL' WHEN 3 THEN 'SET DEFAULT' ELSE 'NO ACTION' END AS UPDATE_RULE,
            CASE f.delete_referential_action WHEN 1 THEN 'CASCADE' WHEN 2 THEN 'SET NULL' WHEN 3 THEN 'SET DEFAULT' ELSE 'NO ACTION' END AS DELETE_RULE
        FROM __sys_fks f
        JOIN __sys_tables tp ON tp.object_id = f.parent_object_id
        JOIN __sys_schemas sp ON sp.schema_id = tp.schema_id
        JOIN __sys_tables tr ON tr.object_id = f.referenced_object_id
        JOIN __sys_schemas sr ON sr.schema_id = tr.schema_id
        LEFT JOIN __sys_indexes ri ON ri.object_id = tr.object_id AND ri.is_primary_key = 1;

        DROP VIEW IF EXISTS __view_info_check_constraints;
        CREATE VIEW __view_info_check_constraints AS
        SELECT
            tsql_db_name() AS CONSTRAINT_CATALOG,
            s.name AS CONSTRAINT_SCHEMA,
            cc.name AS CONSTRAINT_NAME,
            cc.definition AS CHECK_CLAUSE
        FROM __sys_check_constraints cc
        JOIN __sys_tables t ON t.object_id = cc.parent_object_id
        JOIN __sys_schemas s ON s.schema_id = t.schema_id;

        DROP VIEW IF EXISTS __view_info_parameters;
        CREATE VIEW __view_info_parameters AS
        SELECT
            tsql_db_name() AS SPECIFIC_CATALOG,
            s.name AS SPECIFIC_SCHEMA,
            m.name AS SPECIFIC_NAME,
            p.parameter_id AS ORDINAL_POSITION,
            CASE WHEN p.is_output = 1 THEN 'INOUT' ELSE 'IN' END AS PARAMETER_MODE,
            'NO' AS IS_RESULT,
            p.name AS PARAMETER_NAME,
            COALESCE(tp.name, 'sql_variant') AS DATA_TYPE,
            p.max_length AS CHARACTER_MAXIMUM_LENGTH,
            p.precision AS NUMERIC_PRECISION,
            p.scale AS NUMERIC_SCALE
        FROM __sys_parameters p
        JOIN __sys_modules m ON m.object_id = p.object_id
        JOIN __sys_schemas s ON s.schema_id = m.schema_id
        LEFT JOIN __sys_types tp ON tp.system_type_id = p.system_type_id AND tp.user_type_id = p.system_type_id;

        DROP VIEW IF EXISTS __view_info_domains;
        CREATE VIEW __view_info_domains AS
        SELECT
            tsql_db_name() AS DOMAIN_CATALOG,
            s.name AS DOMAIN_SCHEMA,
            at.name AS DOMAIN_NAME,
            LOWER(COALESCE((SELECT tp.name FROM __sys_types tp WHERE tp.system_type_id = at.system_type_id AND tp.user_type_id = at.system_type_id LIMIT 1), at.base_type)) AS DATA_TYPE,
            CASE
                WHEN at.system_type_id IN (175, 167) THEN at.max_length
                WHEN at.system_type_id IN (239, 231) THEN CASE WHEN at.max_length < 0 THEN -1 ELSE at.max_length / 2 END
                WHEN at.system_type_id IN (173, 165) THEN at.max_length
                WHEN at.system_type_id IN (35, 99, 34) THEN 2147483647
                ELSE NULL
            END AS CHARACTER_MAXIMUM_LENGTH,
            CASE
                WHEN at.system_type_id IN (175, 167, 239, 231, 173, 165) THEN at.max_length
                WHEN at.system_type_id IN (35, 99, 34) THEN 2147483647
                ELSE NULL
            END AS CHARACTER_OCTET_LENGTH,
            CAST(NULL AS TEXT) AS COLLATION_CATALOG,
            CAST(NULL AS TEXT) AS COLLATION_SCHEMA,
            CASE WHEN at.system_type_id IN (175, 167, 239, 231, 35, 99) THEN 'SQL_Latin1_General_CP1_CI_AS' ELSE NULL END AS COLLATION_NAME,
            CAST(NULL AS TEXT) AS CHARACTER_SET_CATALOG,
            CAST(NULL AS TEXT) AS CHARACTER_SET_SCHEMA,
            CASE
                WHEN at.system_type_id IN (175, 167, 35) THEN 'iso_1'
                WHEN at.system_type_id IN (239, 231, 99) THEN 'UNICODE'
                ELSE NULL
            END AS CHARACTER_SET_NAME,
            CASE
                WHEN at.system_type_id IN (48, 52, 56, 127, 106, 108, 60, 122, 59, 62) THEN
                    CASE WHEN at.precision > 0 THEN at.precision
                    ELSE CASE at.system_type_id
                        WHEN 48 THEN 3 WHEN 52 THEN 5 WHEN 56 THEN 10 WHEN 127 THEN 19
                        WHEN 60 THEN 19 WHEN 122 THEN 10 WHEN 59 THEN 24 WHEN 62 THEN 53
                        ELSE 18 END
                    END
                ELSE NULL
            END AS NUMERIC_PRECISION,
            CASE
                WHEN at.system_type_id IN (48, 52, 56, 127, 106, 108, 60, 122) THEN 10
                WHEN at.system_type_id IN (59, 62) THEN 2
                ELSE NULL
            END AS NUMERIC_PRECISION_RADIX,
            CASE
                WHEN at.system_type_id IN (48, 52, 56, 127) THEN 0
                WHEN at.system_type_id IN (60, 122) THEN 4
                WHEN at.system_type_id IN (106, 108) THEN at.scale
                ELSE NULL
            END AS NUMERIC_SCALE,
            CASE
                WHEN at.system_type_id IN (40, 58) THEN 0
                WHEN at.system_type_id = 61 THEN 3
                WHEN at.system_type_id IN (41, 42, 43) THEN at.scale
                ELSE NULL
            END AS DATETIME_PRECISION,
            CAST(NULL AS TEXT) AS DOMAIN_DEFAULT
        FROM __sys_alias_types at
        JOIN __sys_schemas s ON s.schema_id = at.schema_id
        UNION ALL
        SELECT
            tsql_db_name() AS DOMAIN_CATALOG,
            s.name AS DOMAIN_SCHEMA,
            tt.name AS DOMAIN_NAME,
            'table type' AS DATA_TYPE,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL
        FROM __sys_table_types tt
        JOIN __sys_schemas s ON s.schema_id = tt.schema_id;

        DROP VIEW IF EXISTS __view_sys_key_constraints;
        CREATE VIEW __view_sys_key_constraints AS
        SELECT
            i.name AS name,
            (1500000 + i.object_id * 100 + i.index_id) AS object_id,
            t.schema_id AS schema_id,
            i.object_id AS parent_object_id,
            (CASE WHEN i.is_primary_key = 1 THEN 'PK' ELSE 'UQ' END) AS type,
            CASE WHEN i.is_primary_key = 1 THEN 'PRIMARY_KEY_CONSTRAINT' ELSE 'UNIQUE_CONSTRAINT' END AS type_desc,
            i.index_id AS unique_index_id
        FROM __sys_indexes i
        JOIN __sys_tables t ON t.object_id = i.object_id
        WHERE i.is_primary_key = 1 OR i.is_unique = 1;

        DROP VIEW IF EXISTS __view_sys_check_constraints;
        CREATE VIEW __view_sys_check_constraints AS
        SELECT
            cc.name AS name,
            cc.object_id AS object_id,
            t.schema_id AS schema_id,
            cc.parent_object_id AS parent_object_id,
            cc.parent_column_id AS parent_column_id,
            cc.definition AS definition,
            cc.is_disabled AS is_disabled,
            cc.is_not_trusted AS is_not_trusted
        FROM __sys_check_constraints cc
        JOIN __sys_tables t ON t.object_id = cc.parent_object_id;

        DROP VIEW IF EXISTS __view_sys_partition_functions;
        CREATE VIEW __view_sys_partition_functions AS
        SELECT name, function_id, 'R' AS type, 'RANGE' AS type_desc, fanout, boundary_value_on_right
        FROM __sys_partition_functions;

        DROP VIEW IF EXISTS __view_sys_partition_range_values;
        CREATE VIEW __view_sys_partition_range_values AS
        SELECT function_id, boundary_id, 1 AS parameter_id, value_text AS value
        FROM __sys_partition_range_values;

        DROP VIEW IF EXISTS __view_sys_partition_schemes;
        CREATE VIEW __view_sys_partition_schemes AS
        SELECT name, data_space_id, 'PS' AS type, 'PARTITION_SCHEME' AS type_desc, function_id
        FROM __sys_partition_schemes;

        DROP VIEW IF EXISTS __view_sys_triggers;
        CREATE VIEW __view_sys_triggers AS
        SELECT
            m.name AS name,
            m.object_id AS object_id,
            tr.parent_class AS parent_class,
            CASE WHEN tr.parent_class = 0 THEN 'DATABASE'
                 WHEN tr.parent_class = 100 THEN 'SERVER'
                 ELSE 'OBJECT_OR_COLUMN' END AS parent_class_desc,
            tr.parent_object_id AS parent_id,
            ('TR' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
            'SQL_TRIGGER' AS type_desc,
            tr.is_instead_of AS is_instead_of_trigger,
            tr.is_disabled AS is_disabled,
            m.create_date AS create_date,
            m.modify_date AS modify_date
        FROM __sys_triggers tr
        JOIN __sys_modules m ON m.object_id = tr.object_id;

        DROP VIEW IF EXISTS __view_sys_trigger_events;
        CREATE VIEW __view_sys_trigger_events AS
        SELECT tr.object_id AS object_id, 1 AS type, 'INSERT' AS type_desc FROM __sys_triggers tr WHERE tr.on_insert = 1
        UNION ALL
        SELECT tr.object_id AS object_id, 2 AS type, 'UPDATE' AS type_desc FROM __sys_triggers tr WHERE tr.on_update = 1
        UNION ALL
        SELECT tr.object_id AS object_id, 3 AS type, 'DELETE' AS type_desc FROM __sys_triggers tr WHERE tr.on_delete = 1;

        DROP VIEW IF EXISTS __view_sys_parameters;
        CREATE VIEW __view_sys_parameters AS
        SELECT object_id, name, parameter_id, system_type_id, system_type_id AS user_type_id,
               max_length, precision, scale, is_output, 0 AS is_cursor_ref,
               has_default_value, 0 AS is_xml_document, NULL AS default_value,
               0 AS xml_collection_id, is_readonly, 1 AS is_nullable,
               NULL AS encryption_type, NULL AS encryption_type_desc,
               NULL AS encryption_algorithm_name, NULL AS column_encryption_key_id,
               NULL AS column_encryption_key_database_name
        FROM __sys_parameters;

        DROP VIEW IF EXISTS __view_sys_identity_columns;
        CREATE VIEW __view_sys_identity_columns AS
        SELECT c.object_id AS object_id, c.name AS name, c.column_id AS column_id,
               c.system_type_id AS system_type_id, c.system_type_id AS user_type_id,
               c.max_length AS max_length, c.precision AS precision, c.scale AS scale,
               c.identity_seed AS seed_value, c.identity_increment AS increment_value,
               COALESCE((SELECT sq.seq FROM sqlite_sequence sq JOIN __sys_tables t ON t.physical_name = sq.name WHERE t.object_id = c.object_id), NULL) AS last_value
        FROM __sys_columns c
        WHERE c.is_identity = 1;

        DROP VIEW IF EXISTS __view_sys_computed_columns;
        CREATE VIEW __view_sys_computed_columns AS
        SELECT c.object_id AS object_id, c.name AS name, c.column_id AS column_id,
               c.system_type_id AS system_type_id, c.system_type_id AS user_type_id,
               c.default_expr AS definition, 0 AS is_persisted
        FROM __sys_columns c
        WHERE c.is_computed = 1;

        DROP VIEW IF EXISTS __view_sys_table_types;
        CREATE VIEW __view_sys_table_types AS
        SELECT name, 243 AS system_type_id, type_table_object_id AS user_type_id,
               schema_id, type_table_object_id, 1 AS is_user_defined, 1 AS is_table_type
        FROM __sys_table_types;

        DROP VIEW IF EXISTS __view_sys_synonyms;
        CREATE VIEW __view_sys_synonyms AS
        SELECT name, object_id, schema_id, 0 AS parent_object_id,
               ('SN' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type, 'SYNONYM' AS type_desc,
               base_object_name, create_date, modify_date
        FROM __sys_synonyms;

        DROP VIEW IF EXISTS __view_sys_extended_properties;
        CREATE VIEW __view_sys_extended_properties AS
        SELECT class, class_desc, major_id, minor_id, name, value
        FROM __sys_extended_properties;

        DROP VIEW IF EXISTS __view_sys_partitions;
        CREATE VIEW __view_sys_partitions AS
        SELECT
            (4000000 + t.object_id * 10) AS partition_id,
            t.object_id AS object_id,
            0 AS index_id,
            1 AS partition_number,
            (4000000 + t.object_id * 10) AS hobt_id,
            0 AS rows,
            0 AS filestream_filegroup_id,
            0 AS data_compression,
            'NONE' AS data_compression_desc,
            0 AS xml_compression,
            'OFF' AS xml_compression_desc
        FROM __sys_tables t
        WHERE NOT EXISTS (
            SELECT 1 FROM __sys_indexes i WHERE i.object_id = t.object_id AND i.index_id = 1
        )
        UNION ALL
        SELECT
            (4000000 + i.object_id * 10 + i.index_id) AS partition_id,
            i.object_id AS object_id,
            i.index_id AS index_id,
            1 AS partition_number,
            (4000000 + i.object_id * 10 + i.index_id) AS hobt_id,
            0 AS rows,
            0 AS filestream_filegroup_id,
            0 AS data_compression,
            'NONE' AS data_compression_desc,
            0 AS xml_compression,
            'OFF' AS xml_compression_desc
        FROM __sys_indexes i;

        DROP VIEW IF EXISTS __view_sys_allocation_units;
        CREATE VIEW __view_sys_allocation_units AS
        SELECT
            p.partition_id AS allocation_unit_id,
            1 AS type,
            'IN_ROW_DATA' AS type_desc,
            p.partition_id AS container_id,
            0 AS total_pages,
            0 AS used_pages,
            0 AS data_pages
        FROM __view_sys_partitions p;

        DROP VIEW IF EXISTS __view_sys_database_files;
        CREATE VIEW __view_sys_database_files AS
        SELECT 1 AS file_id, 0 AS type, 'ROWS' AS type_desc, tsql_db_name() AS name,
               (tsql_db_name() || '.db') AS physical_name, 0 AS state, 'ONLINE' AS state_desc, 1024 AS size
        UNION ALL
        SELECT 2 AS file_id, 1 AS type, 'LOG' AS type_desc, (tsql_db_name() || '_log') AS name,
               (tsql_db_name() || '.db-wal') AS physical_name, 0 AS state, 'ONLINE' AS state_desc, 256 AS size;

        DROP VIEW IF EXISTS __view_sys_master_files;
        CREATE VIEW __view_sys_master_files AS
        SELECT d.database_id AS database_id, 1 AS file_id, 0 AS type, 'ROWS' AS type_desc,
               d.name AS name, (d.name || '.db') AS physical_name, 0 AS state, 'ONLINE' AS state_desc, 1024 AS size
        FROM __sys_databases_cache d;

        DROP VIEW IF EXISTS __view_sys_server_principals;
        CREATE VIEW __view_sys_server_principals AS
        SELECT
            name,
            principal_id,
            CAST(X'01' AS BLOB) AS sid,
            type,
            type_desc,
            is_disabled,
            create_date,
            modify_date,
            default_database_name,
            default_language_name,
            CAST(NULL AS INTEGER) AS credential_id,
            CAST(1 AS INTEGER) AS owning_principal_id,
            is_fixed_role
        FROM __sys_server_principals_cache;

        DROP VIEW IF EXISTS __view_sys_servers;
        CREATE VIEW __view_sys_servers AS
        SELECT server_id, name, product, provider, data_source, catalog, is_linked, is_data_access_enabled
        FROM __sys_servers_cache;

        DROP VIEW IF EXISTS __view_sys_sysprocesses;
        CREATE VIEW __view_sys_sysprocesses AS
        SELECT tsql_spid() AS spid, 0 AS blocked,
               COALESCE((SELECT database_id FROM __sys_databases_cache WHERE name = tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1) AS dbid,
               tsql_original_login() AS loginame,
               tsql_original_login() AS loginname,
               'sleeping' AS status, 'SELECT' AS cmd, tsql_db_name() AS db_name,
               'pockettsql-client' AS hostname, 'pockettsql-client' AS program_name,
               '' AS nt_domain, '' AS nt_username, '000000000000' AS net_address,
               'TCP/IP' AS net_library, 0 AS ecid, 0 AS kpid,
               tsql_host_id() AS hostprocess;

        DROP VIEW IF EXISTS __view_sys_dm_exec_sessions;
        CREATE VIEW __view_sys_dm_exec_sessions AS
        SELECT tsql_spid() AS session_id, tsql_original_login() AS login_name, 'pockettsql-client' AS host_name,
               'pockettsql-client' AS program_name, 'running' AS status, 'SQL_Latin1_General_CP1_CI_AS' AS collation_name,
               tsql_session_prop('language') AS language, 4 AS client_version, 'Core Microsoft SqlClient Data Provider' AS client_interface_name,
               tsql_session_prop('date_format') AS date_format, tsql_session_prop('date_first') AS date_first,
               tsql_session_prop('text_size') AS text_size, tsql_session_prop('quoted_identifier') AS quoted_identifier,
               tsql_session_prop('arithabort') AS arithabort, tsql_session_prop('ansi_null_dflt_on') AS ansi_null_dflt_on,
               tsql_session_prop('ansi_defaults') AS ansi_defaults, tsql_session_prop('ansi_warnings') AS ansi_warnings,
               tsql_session_prop('ansi_padding') AS ansi_padding, tsql_session_prop('ansi_nulls') AS ansi_nulls,
               tsql_session_prop('concat_null_yields_null') AS concat_null_yields_null,
               tsql_session_prop('transaction_isolation_level') AS transaction_isolation_level,
               tsql_session_prop('lock_timeout') AS lock_timeout, tsql_session_prop('deadlock_priority') AS deadlock_priority,
               tsql_session_prop('row_count') AS row_count, tsql_session_prop('prev_error') AS prev_error,
               tsql_original_login() AS original_login_name, '' AS nt_domain, '' AS nt_user_name,
               CURRENT_TIMESTAMP AS login_time, CAST(tsql_host_id() AS INTEGER) AS host_process_id,
               COALESCE((SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = tsql_db_name() LIMIT 1), 1) AS database_id,
               1 AS is_user_process;

        DROP VIEW IF EXISTS __view_sys_sysdatabases;
        CREATE VIEW __view_sys_sysdatabases AS
        SELECT name, database_id AS dbid, X'01' AS sid, 0 AS mode, 0 AS status,
               0 AS status2, create_date AS crdate, '1900-01-01 00:00:00.000' AS reserved,
               0 AS category, compatibility_level AS cmptlevel, '' AS filename, 957 AS version
        FROM __sys_databases_cache;

        DROP VIEW IF EXISTS __view_sys_dm_exec_connections;
        CREATE VIEW __view_sys_dm_exec_connections AS
        SELECT tsql_spid() AS session_id, tsql_spid() AS connection_id, 'TCP' AS net_transport, 'TSQL' AS protocol_type,
               1946157060 AS protocol_version, 4 AS endpoint_id, 'FALSE' AS encrypt_option, 'SQL' AS auth_scheme,
               0 AS node_affinity, 0 AS num_reads, 0 AS num_writes, CURRENT_TIMESTAMP AS connect_time,
               '127.0.0.1' AS client_net_address, 0 AS client_tcp_port,
               '127.0.0.1' AS local_net_address, 1434 AS local_tcp_port,
               NULL AS most_recent_sql_handle;

        DROP VIEW IF EXISTS __view_sys_dm_exec_requests;
        CREATE VIEW __view_sys_dm_exec_requests AS
        SELECT tsql_spid() AS session_id, 0 AS request_id, 'running' AS status, 'SELECT' AS command, 0 AS blocking_session_id;

        DROP VIEW IF EXISTS __view_sys_dm_db_index_usage_stats;
        CREATE VIEW __view_sys_dm_db_index_usage_stats AS
        SELECT 1 AS database_id, object_id, index_id, 0 AS user_seeks, 0 AS user_scans, 0 AS user_lookups, 0 AS user_updates
        FROM __sys_indexes;

        DROP VIEW IF EXISTS __view_sys_fulltext_catalogs;
        CREATE VIEW __view_sys_fulltext_catalogs AS
        SELECT fulltext_catalog_id, name, is_default FROM __sys_fulltext_catalogs;

        DROP VIEW IF EXISTS __view_sys_spt_tablecollations_view;
        CREATE VIEW __view_sys_spt_tablecollations_view AS
        SELECT
            c.object_id AS object_id,
            o.schema_id AS schema_id,
            c.column_id AS colid,
            c.name AS name,
            tsql_collationproperty(c.collation_name, 'tdscollation') AS tds_collation_28,
            tsql_collationproperty(c.collation_name, 'tdscollation') AS tds_collation_90,
            tsql_collationproperty(c.collation_name, 'tdscollation') AS tds_collation_100,
            c.collation_name AS collation_28,
            c.collation_name AS collation_90,
            c.collation_name AS collation_100
        FROM __sys_columns c
        INNER JOIN __sys_tables o ON o.object_id = c.object_id;

        DROP VIEW IF EXISTS __view_sys_fulltext_indexes;
        CREATE VIEW __view_sys_fulltext_indexes AS
        SELECT object_id, unique_index_id, fulltext_catalog_id, is_enabled FROM __sys_fulltext_indexes;

        DROP VIEW IF EXISTS __view_sys_service_message_types;
        CREATE VIEW __view_sys_service_message_types AS
        SELECT message_type_id, name, validation FROM __sys_service_message_types;

        DROP VIEW IF EXISTS __view_sys_service_contracts;
        CREATE VIEW __view_sys_service_contracts AS
        SELECT service_contract_id, name FROM __sys_service_contracts;

        DROP VIEW IF EXISTS __view_sys_service_queues;
        CREATE VIEW __view_sys_service_queues AS
        SELECT name, object_id, schema_id, 0 AS parent_object_id,
               ('SQ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type, 'SERVICE_QUEUE' AS type_desc,
               is_receive_enabled, is_enqueue_enabled
        FROM __sys_service_queues;

        DROP VIEW IF EXISTS __view_sys_services;
        CREATE VIEW __view_sys_services AS
        SELECT service_id, name, service_queue_id FROM __sys_services;

        DROP VIEW IF EXISTS __view_sys_time_zone_info;
        CREATE VIEW __view_sys_time_zone_info AS
        SELECT name, current_utc_offset, is_currently_dst FROM __sys_time_zone_info;

        DROP VIEW IF EXISTS __view_sys_change_tracking_databases;
        CREATE VIEW __view_sys_change_tracking_databases AS
        SELECT 1 AS database_id, 1 AS is_auto_cleanup_on, retention_hours AS retention_period, 3 AS retention_period_units, 'HOURS' AS retention_period_units_desc, 0 AS max_cleanup_version
        FROM __sys_ct_state WHERE enabled = 1;

        DROP VIEW IF EXISTS __view_sys_change_tracking_tables;
        CREATE VIEW __view_sys_change_tracking_tables AS
        SELECT object_id, track_columns_updated AS is_track_columns_updated_on, min_valid_version, 0 AS begin_version, 0 AS cleanup_version
        FROM __sys_ct_tables;

        DROP VIEW IF EXISTS __view_cdc_change_tables;
        CREATE VIEW __view_cdc_change_tables AS
        SELECT ct_object_id AS object_id, source_object_id, capture_instance, '2026-01-01 00:00:00' AS create_date, supports_net_changes, role_name, start_lsn
        FROM __sys_cdc_tables;

        DROP VIEW IF EXISTS __view_sys_dm_database_encryption_keys;
        CREATE VIEW __view_sys_dm_database_encryption_keys AS
        SELECT database_id, database_name, encryption_state, key_algorithm, key_length, encryptor_name, create_date
        FROM __sys_tde_keys;

        DROP VIEW IF EXISTS __view_sys_certificates;
        CREATE VIEW __view_sys_certificates AS
        SELECT name, certificate_id, 1 AS principal_id,
               'MK' AS pvt_key_encryption_type,
               'ENCRYPTED_BY_MASTER_KEY' AS pvt_key_encryption_type_desc,
               1 AS is_active_for_begin_dialog,
               subject AS issuer_name,
               CAST(certificate_id AS TEXT) AS cert_serial_number,
               CAST(NULL AS BLOB) AS sid,
               CAST(NULL AS TEXT) AS string_sid,
               subject,
               '2099-12-31 00:00:00.000' AS expiry_date,
               create_date AS start_date,
               thumbprint,
               CAST(NULL AS TEXT) AS attested_by,
               CAST(NULL AS TEXT) AS pvt_key_last_backup_date,
               2048 AS key_length
        FROM __sys_certificates;

        DROP VIEW IF EXISTS __view_sys_assemblies;
        CREATE VIEW __view_sys_assemblies AS
        SELECT '' AS name, 1 AS principal_id, 0 AS assembly_id,
               '' AS clr_name, 1 AS permission_set,
               'SAFE_ACCESS' AS permission_set_desc,
               1 AS is_visible,
               '2022-01-01 00:00:00.000' AS create_date,
               '2022-01-01 00:00:00.000' AS modify_date,
               0 AS is_user_defined
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_symmetric_keys;
        CREATE VIEW __view_sys_symmetric_keys AS
        SELECT id AS symmetric_key_id, '##MS_DatabaseMasterKey##' AS name, 256 AS key_length, 'AES_256' AS key_algorithm, create_date, X'00000000000000000000000000000000' AS key_guid, 'AES_256' AS algorithm_desc
        FROM __sys_master_keys
        UNION ALL
        SELECT symmetric_key_id + 100 AS symmetric_key_id, name, key_length, key_algorithm, create_date, key_guid, key_algorithm AS algorithm_desc
        FROM __sys_symmetric_keys;

        DROP VIEW IF EXISTS __view_sys_column_master_keys;
        CREATE VIEW __view_sys_column_master_keys AS
        SELECT column_master_key_id, name, key_store_provider_name, key_path, create_date
        FROM __sys_column_master_keys;

        DROP VIEW IF EXISTS __view_sys_column_encryption_keys;
        CREATE VIEW __view_sys_column_encryption_keys AS
        SELECT column_encryption_key_id, name, create_date
        FROM __sys_column_encryption_keys;

        DROP VIEW IF EXISTS __view_sys_column_encryption_key_values;
        CREATE VIEW __view_sys_column_encryption_key_values AS
        SELECT column_encryption_key_id, column_master_key_id, encrypted_value, encryption_algorithm_name
        FROM __sys_column_encryption_key_values;

        DROP VIEW IF EXISTS __view_sys_query_store_query_text;
        CREATE VIEW __view_sys_query_store_query_text AS
        SELECT query_text_id, query_sql_text
        FROM __sys_query_store_query_text;

        DROP VIEW IF EXISTS __view_sys_query_store_query;
        CREATE VIEW __view_sys_query_store_query AS
        SELECT query_id, query_text_id, object_id, count_compiles, last_execution_time
        FROM __sys_query_store_query;

        DROP VIEW IF EXISTS __view_sys_query_store_plan;
        CREATE VIEW __view_sys_query_store_plan AS
        SELECT plan_id, query_id, query_plan, is_forced_plan, last_execution_time
        FROM __sys_query_store_plan;

        DROP VIEW IF EXISTS __view_sys_query_store_runtime_stats;
        CREATE VIEW __view_sys_query_store_runtime_stats AS
        SELECT runtime_stats_id, plan_id, count_executions, avg_duration, last_duration, avg_logical_io_reads, last_execution_time
        FROM __sys_query_store_runtime_stats;

        DROP VIEW IF EXISTS __view_sys_sql_dependencies;
        CREATE VIEW __view_sys_sql_dependencies AS
        SELECT DISTINCT
            0 AS class,
            'OBJECT_OR_COLUMN' AS class_desc,
            m.object_id AS object_id,
            0 AS column_id,
            t.object_id AS referenced_major_id,
            0 AS referenced_minor_id,
            1 AS is_selected,
            0 AS is_updated,
            0 AS is_select_all
        FROM __sys_modules m
        JOIN __sys_tables t
          ON t.is_user_table = 1
         AND instr(LOWER(m.definition), LOWER(t.name)) > 0;

        DROP VIEW IF EXISTS __view_sys_sql_expression_dependencies;
        CREATE VIEW __view_sys_sql_expression_dependencies AS
        SELECT DISTINCT
            m.object_id AS referencing_id,
            0 AS referencing_minor_id,
            1 AS referencing_class,
            'OBJECT_OR_COLUMN' AS referencing_class_desc,
            0 AS is_schema_bound_reference,
            1 AS referenced_class,
            'OBJECT_OR_COLUMN' AS referenced_class_desc,
            NULL AS referenced_server_name,
            NULL AS referenced_database_name,
            s.name AS referenced_schema_name,
            t.name AS referenced_entity_name,
            t.object_id AS referenced_id,
            0 AS referenced_minor_id,
            0 AS is_caller_dependent,
            0 AS is_ambiguous
        FROM __sys_modules m
        JOIN __sys_tables t
          ON t.is_user_table = 1
         AND instr(LOWER(m.definition), LOWER(t.name)) > 0
        JOIN __sys_schemas s ON s.schema_id = t.schema_id;

        DROP VIEW IF EXISTS __view_sys_data_spaces;
        CREATE VIEW __view_sys_data_spaces AS
        SELECT 1 AS data_space_id, 'PRIMARY' AS name, 'FG' AS type, 'ROWS_FILEGROUP' AS type_desc, 1 AS is_default, 0 AS is_system;

        DROP VIEW IF EXISTS __view_sys_messages;
        CREATE VIEW __view_sys_messages AS
        SELECT message_id, language_id, severity, is_event_logged, text FROM __sys_messages_cache
        UNION ALL
        SELECT 50000 AS message_id, 1033 AS language_id, 16 AS severity, 0 AS is_event_logged, '%s' AS text
        WHERE NOT EXISTS (SELECT 1 FROM __sys_messages_cache WHERE message_id = 50000);

        DROP VIEW IF EXISTS __view_sys_sysmessages;
        CREATE VIEW __view_sys_sysmessages AS
        SELECT message_id AS error, severity, 0 AS dlevel, text AS description, language_id AS msglangid
        FROM __view_sys_messages;

        DROP VIEW IF EXISTS __view_sys_sysconfigures;
        CREATE VIEW __view_sys_sysconfigures AS
        SELECT configuration_id AS config, value, name AS comment,
               CASE WHEN is_dynamic = 1 THEN 1 ELSE 0 END AS status
        FROM __sys_configs_cache;

        DROP VIEW IF EXISTS __view_sys_sysusers;
        CREATE VIEW __view_sys_sysusers AS
        SELECT principal_id AS uid,
               CASE WHEN type = 'R' THEN 0 ELSE 1 END AS status,
               name,
               CAST(principal_id AS BLOB) AS sid,
               0 AS roles,
               create_date AS createdate,
               create_date AS updatedate,
               CASE WHEN type = 'R' THEN 1 ELSE 0 END AS islogin,
               CASE WHEN type = 'R' THEN 1 ELSE 0 END AS issqlrole,
               CASE WHEN type = 'S' THEN 1 ELSE 0 END AS issqluser
        FROM __sys_principals;

        DROP VIEW IF EXISTS __view_sys_syslogins;
        CREATE VIEW __view_sys_syslogins AS
        SELECT sid, 0 AS status, create_date AS createdate, create_date AS updatedate,
               name, dbname, 'us_english' AS language,
               CASE WHEN name = 'sa' COLLATE SQL_Latin1_General_CP1_CI_AS THEN 1 ELSE 0 END AS sysadmin,
               CASE WHEN name = 'sa' COLLATE SQL_Latin1_General_CP1_CI_AS THEN 1 ELSE 0 END AS securityadmin,
               CASE WHEN name = 'sa' COLLATE SQL_Latin1_General_CP1_CI_AS THEN 1 ELSE 0 END AS serveradmin,
               CASE WHEN name = 'sa' COLLATE SQL_Latin1_General_CP1_CI_AS THEN 1 ELSE 0 END AS setupadmin,
               CASE WHEN name = 'sa' COLLATE SQL_Latin1_General_CP1_CI_AS THEN 1 ELSE 0 END AS processadmin,
               CASE WHEN name = 'sa' COLLATE SQL_Latin1_General_CP1_CI_AS THEN 1 ELSE 0 END AS diskadmin,
               CASE WHEN name = 'sa' COLLATE SQL_Latin1_General_CP1_CI_AS THEN 1 ELSE 0 END AS dbcreator,
               CASE WHEN name = 'sa' COLLATE SQL_Latin1_General_CP1_CI_AS THEN 1 ELSE 0 END AS bulkadmin,
               name AS loginname
        FROM __sys_syslogins_cache;

        DROP VIEW IF EXISTS __view_sys_sysmembers;
        CREATE VIEW __view_sys_sysmembers AS
        SELECT role_principal_id AS groupuid, member_principal_id AS memberuid
        FROM __sys_role_members;

        DROP VIEW IF EXISTS __view_sys_server_permissions;
        CREATE VIEW __view_sys_server_permissions AS
        SELECT 'SERVER' AS class_desc, 0 AS major_id, 0 AS minor_id,
               1 AS grantee_principal_id, 1 AS grantor_principal_id,
               'COSQ' AS type, 'CONNECT SQL' AS permission_name, 'G' AS state, 'GRANT' AS state_desc;

        DROP VIEW IF EXISTS __view_sys_server_role_members;
        CREATE VIEW __view_sys_server_role_members AS
        SELECT role_principal_id, member_principal_id
        FROM __sys_server_role_members_cache;

        DROP VIEW IF EXISTS __view_sys_stats_columns;
        CREATE VIEW __view_sys_stats_columns AS
        SELECT ic.object_id, ic.index_id AS stats_id, ic.key_ordinal AS stats_column_id, ic.column_id
        FROM __sys_index_columns ic
        WHERE ic.is_included_column = 0;

        DROP VIEW IF EXISTS __view_sys_all_parameters;
        CREATE VIEW __view_sys_all_parameters AS
        SELECT object_id, name, parameter_id, system_type_id, system_type_id AS user_type_id,
               max_length, precision, scale, is_output, 0 AS is_cursor_ref,
               has_default_value, 0 AS is_xml_document, NULL AS default_value,
               0 AS xml_collection_id, is_readonly, 1 AS is_nullable,
               NULL AS encryption_type, NULL AS encryption_type_desc,
               NULL AS encryption_algorithm_name, NULL AS column_encryption_key_id,
               NULL AS column_encryption_key_database_name
        FROM __sys_parameters;

        DROP VIEW IF EXISTS __view_sys_system_views;
        CREATE VIEW __view_sys_system_views AS
        SELECT 'tables' AS name, -1 AS object_id, 4 AS schema_id, 0 AS parent_object_id, 'V' AS type, 'VIEW' AS type_desc
        UNION ALL SELECT 'columns', -2, 4, 0, 'V', 'VIEW'
        UNION ALL SELECT 'objects', -3, 4, 0, 'V', 'VIEW'
        UNION ALL SELECT 'views', -4, 4, 0, 'V', 'VIEW'
        UNION ALL SELECT 'procedures', -5, 4, 0, 'V', 'VIEW';

        DROP VIEW IF EXISTS __view_sys_system_sql_modules;
        CREATE VIEW __view_sys_system_sql_modules AS
        SELECT object_id, definition, 1 AS uses_ansi_nulls, 1 AS uses_quoted_identifier,
               1 AS is_schema_bound, 1 AS uses_database_collation, 0 AS is_recompiled,
               0 AS null_on_null_input, CAST(NULL AS INTEGER) AS execute_as_principal_id,
               0 AS uses_native_compilation
        FROM __sys_modules
        WHERE object_id < 0;

        DROP VIEW IF EXISTS __view_sys_xml_schema_collections;
        CREATE VIEW __view_sys_xml_schema_collections AS
        SELECT 1 AS xml_collection_id, 4 AS schema_id, 1 AS principal_id, 'sys' AS name,
               '2022-01-01 00:00:00.000' AS create_date, '2022-01-01 00:00:00.000' AS modify_date;

        DROP VIEW IF EXISTS __view_sys_dm_tran_locks;
        CREATE VIEW __view_sys_dm_tran_locks AS
        SELECT resource_type, resource_database_id, resource_associated_entity_id,
               resource_description, request_mode, request_type, request_status, request_session_id
        FROM __sys_dm_tran_locks_cache;

        DROP VIEW IF EXISTS __view_sys_dm_os_sys_info;
        CREATE VIEW __view_sys_dm_os_sys_info AS
        SELECT 4 AS cpu_count, 1 AS hyperthread_ratio, 8388608 AS physical_memory_kb,
               8388608 AS virtual_memory_kb, 4 AS max_workers_count, 1 AS scheduler_count;

        DROP VIEW IF EXISTS __view_sys_dm_os_host_info;
        CREATE VIEW __view_sys_dm_os_host_info AS
        SELECT 'Linux' AS host_platform,
               '' AS host_distribution,
               '' AS host_release,
               '' AS host_service_pack_level,
               CAST(NULL AS INTEGER) AS host_sku,
               1033 AS os_language_version;

        DROP VIEW IF EXISTS __view_sys_dm_db_partition_stats;
        CREATE VIEW __view_sys_dm_db_partition_stats AS
        SELECT p.partition_id, p.object_id, p.index_id, p.partition_number,
               COALESCE(ts.row_count, p.rows) AS row_count,
               COALESCE(ts.page_count, 1) AS in_row_data_page_count,
               COALESCE(ts.page_count, 1) AS used_page_count,
               COALESCE(ts.page_count, 1) AS reserved_page_count
        FROM __view_sys_partitions p
        LEFT JOIN __sys_table_stats ts ON ts.object_id = p.object_id;

        DROP VIEW IF EXISTS __view_sys_dm_hadr_database_replica_states;
        CREATE VIEW __view_sys_dm_hadr_database_replica_states AS
        SELECT database_id, is_local, synchronization_state, synchronization_state_desc,
               synchronization_health, synchronization_health_desc, is_primary_replica
        FROM __sys_dm_hadr_replica_states_cache;

        DROP VIEW IF EXISTS __view_info_table_privileges;
        CREATE VIEW __view_info_table_privileges AS
        SELECT 'dbo' AS GRANTOR, pr.name AS GRANTEE, tsql_db_name() AS TABLE_CATALOG,
               s.name AS TABLE_SCHEMA, t.name AS TABLE_NAME,
               p.permission_name AS PRIVILEGE_TYPE, 'NO' AS IS_GRANTABLE
        FROM __sys_permissions p
        JOIN __sys_principals pr ON pr.principal_id = p.grantee_principal_id
        JOIN __sys_tables t ON t.object_id = p.major_id
        JOIN __sys_schemas s ON s.schema_id = t.schema_id
        WHERE p.class_desc = 'OBJECT_OR_COLUMN' AND p.state = 'G';

        DROP VIEW IF EXISTS __view_info_column_privileges;
        CREATE VIEW __view_info_column_privileges AS
        SELECT 'dbo' AS GRANTOR, pr.name AS GRANTEE, tsql_db_name() AS TABLE_CATALOG,
               s.name AS TABLE_SCHEMA, t.name AS TABLE_NAME, c.name AS COLUMN_NAME,
               p.permission_name AS PRIVILEGE_TYPE, 'NO' AS IS_GRANTABLE
        FROM __sys_permissions p
        JOIN __sys_principals pr ON pr.principal_id = p.grantee_principal_id
        JOIN __sys_tables t ON t.object_id = p.major_id
        JOIN __sys_schemas s ON s.schema_id = t.schema_id
        JOIN __sys_columns c ON c.object_id = t.object_id
        WHERE p.class_desc = 'OBJECT_OR_COLUMN' AND p.state = 'G';

        DROP VIEW IF EXISTS __view_info_routine_columns;
        CREATE VIEW __view_info_routine_columns AS
        SELECT tsql_db_name() AS TABLE_CATALOG, s.name AS TABLE_SCHEMA, m.name AS TABLE_NAME,
               CAST(NULL AS TEXT) AS COLUMN_NAME, 0 AS ORDINAL_POSITION, CAST(NULL AS TEXT) AS DATA_TYPE
        FROM __sys_modules m
        JOIN __sys_schemas s ON s.schema_id = m.schema_id
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_info_view_table_usage;
        CREATE VIEW __view_info_view_table_usage AS
        SELECT DISTINCT tsql_db_name() AS VIEW_CATALOG, sv.name AS VIEW_SCHEMA, m.name AS VIEW_NAME,
               tsql_db_name() AS TABLE_CATALOG, st.name AS TABLE_SCHEMA, t.name AS TABLE_NAME
        FROM __sys_modules m
        JOIN __sys_schemas sv ON sv.schema_id = m.schema_id
        JOIN __sys_tables t ON t.is_user_table = 1 AND instr(LOWER(m.definition), LOWER(t.name)) > 0
        JOIN __sys_schemas st ON st.schema_id = t.schema_id
        WHERE m.object_type = 'V';

        DROP VIEW IF EXISTS __view_info_view_column_usage;
        CREATE VIEW __view_info_view_column_usage AS
        SELECT DISTINCT tsql_db_name() AS VIEW_CATALOG, sv.name AS VIEW_SCHEMA, m.name AS VIEW_NAME,
               tsql_db_name() AS TABLE_CATALOG, st.name AS TABLE_SCHEMA, t.name AS TABLE_NAME, c.name AS COLUMN_NAME
        FROM __sys_modules m
        JOIN __sys_schemas sv ON sv.schema_id = m.schema_id
        JOIN __sys_tables t ON t.is_user_table = 1 AND instr(LOWER(m.definition), LOWER(t.name)) > 0
        JOIN __sys_schemas st ON st.schema_id = t.schema_id
        JOIN __sys_columns c ON c.object_id = t.object_id AND instr(LOWER(m.definition), LOWER(c.name)) > 0
        WHERE m.object_type = 'V';

        DROP VIEW IF EXISTS __view_info_constraint_table_usage;
        CREATE VIEW __view_info_constraint_table_usage AS
        SELECT TABLE_CATALOG, TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_CATALOG, CONSTRAINT_SCHEMA, CONSTRAINT_NAME
        FROM __view_info_table_constraints;

        DROP VIEW IF EXISTS __view_info_domain_constraints;
        CREATE VIEW __view_info_domain_constraints AS
        SELECT DOMAIN_CATALOG AS CONSTRAINT_CATALOG, DOMAIN_SCHEMA AS CONSTRAINT_SCHEMA,
               ('CK_' || DOMAIN_NAME) AS CONSTRAINT_NAME,
               DOMAIN_CATALOG, DOMAIN_SCHEMA, DOMAIN_NAME, 'NO' AS IS_DEFERRABLE, 'NO' AS INITIALLY_DEFERRED
        FROM __view_info_domains WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_info_sequences;
        CREATE VIEW __view_info_sequences AS
        SELECT
            tsql_db_name() AS SEQUENCE_CATALOG,
            s.name AS SEQUENCE_SCHEMA,
            seq.name AS SEQUENCE_NAME,
            'bigint' AS DATA_TYPE,
            19 AS NUMERIC_PRECISION,
            10 AS NUMERIC_PRECISION_RADIX,
            0 AS NUMERIC_SCALE,
            CAST(seq.current_value AS TEXT) AS START_VALUE,
            CAST(seq.min_value AS TEXT) AS MINIMUM_VALUE,
            CAST(seq.max_value AS TEXT) AS MAXIMUM_VALUE,
            CAST(seq.increment_by AS TEXT) AS INCREMENT,
            seq.is_cycling AS CYCLE_OPTION
        FROM __sys_sequences seq
        JOIN __sys_schemas s ON s.schema_id = seq.schema_id;

        DROP VIEW IF EXISTS __view_info_column_domain_usage;
        CREATE VIEW __view_info_column_domain_usage AS
        SELECT
            tsql_db_name() AS DOMAIN_CATALOG,
            cd.domain_schema AS DOMAIN_SCHEMA,
            cd.domain_name AS DOMAIN_NAME,
            tsql_db_name() AS TABLE_CATALOG,
            st.name AS TABLE_SCHEMA,
            t.name AS TABLE_NAME,
            c.name AS COLUMN_NAME
        FROM __sys_column_domains cd
        JOIN __sys_columns c ON c.object_id = cd.object_id AND c.column_id = cd.column_id
        JOIN __sys_tables t ON t.object_id = cd.object_id
        JOIN __sys_schemas st ON st.schema_id = t.schema_id;

        DROP VIEW IF EXISTS __view_sys_asymmetric_keys;
        CREATE VIEW __view_sys_asymmetric_keys AS
        SELECT
            name,
            1 AS principal_id,
            asymmetric_key_id,
            pvt_key_encryption_type,
            CASE WHEN pvt_key_encryption_type = 'PW' THEN 'ENCRYPTED_BY_PASSWORD' ELSE 'ENCRYPTED_BY_MASTER_KEY' END AS pvt_key_encryption_type_desc,
            thumbprint,
            key_algorithm AS algorithm,
            algorithm_desc,
            key_length,
            public_key,
            create_date
        FROM __sys_asymmetric_keys;

        DROP VIEW IF EXISTS __view_sys_credentials;
        CREATE VIEW __view_sys_credentials AS
        SELECT 0 AS credential_id, '' AS name, '' AS credential_identity,
               CAST(NULL AS TEXT) AS create_date, CAST(NULL AS TEXT) AS modify_date,
               CAST(NULL AS TEXT) AS target_type, CAST(NULL AS INTEGER) AS target_id
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_endpoints;
        CREATE VIEW __view_sys_endpoints AS
        SELECT 'TSQL Default TCP' AS name, 4 AS endpoint_id, 1 AS principal_id,
               2 AS protocol, 'TCP' AS protocol_desc,
               2 AS type, 'TSQL' AS type_desc,
               0 AS state, 'STARTED' AS state_desc, 0 AS is_admin_endpoint;

        DROP VIEW IF EXISTS __view_sys_events;
        CREATE VIEW __view_sys_events AS
        SELECT object_id, 1 AS type, parent_class_desc AS type_desc,
               1 AS is_trigger_event, CAST(NULL AS INTEGER) AS event_group_type,
               CAST(NULL AS TEXT) AS event_group_type_desc
        FROM __view_sys_triggers;

        DROP VIEW IF EXISTS __view_sys_hash_indexes;
        CREATE VIEW __view_sys_hash_indexes AS
        SELECT object_id, name, index_id, 7 AS type, 'NONCLUSTERED HASH' AS type_desc,
               is_unique, 1 AS data_space_id, 0 AS ignore_dup_key,
               is_primary_key, is_unique_constraint, 0 AS fill_factor,
               0 AS is_padded, is_disabled, 1024 AS bucket_count
        FROM __sys_indexes WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_linked_logins;
        CREATE VIEW __view_sys_linked_logins AS
        SELECT server_id, local_principal_id, uses_self_credential, remote_name, modify_date
        FROM __sys_linked_logins_cache;

        DROP VIEW IF EXISTS __view_sys_login_token;
        CREATE VIEW __view_sys_login_token AS
        SELECT 1 AS principal_id, X'01' AS sid, tsql_original_login() AS name,
               'SQL LOGIN' AS type, 'GRANT OR DENY' AS usage;

        DROP VIEW IF EXISTS __view_sys_partition_parameters;
        CREATE VIEW __view_sys_partition_parameters AS
        SELECT pf.function_id, 1 AS parameter_id,
               COALESCE((SELECT tp.system_type_id FROM __sys_types tp WHERE LOWER(tp.name) = LOWER(pf.type_name) LIMIT 1), 56) AS system_type_id,
               COALESCE((SELECT tp.user_type_id FROM __sys_types tp WHERE LOWER(tp.name) = LOWER(pf.type_name) LIMIT 1), 56) AS user_type_id,
               8 AS max_length, 10 AS precision, 0 AS scale,
               'SQL_Latin1_General_CP1_CI_AS' AS collation_name
        FROM __sys_partition_functions pf;

        DROP VIEW IF EXISTS __view_sys_plan_guides;
        CREATE VIEW __view_sys_plan_guides AS
        SELECT 0 AS plan_guide_id, '' AS name, CAST(NULL AS TEXT) AS create_date,
               CAST(NULL AS TEXT) AS modify_date, 0 AS is_disabled, '' AS query_text,
               0 AS scope_type, '' AS scope_type_desc, 0 AS scope_type_id,
               '' AS scope_batch, '' AS parameters, '' AS hints
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_spatial_indexes;
        CREATE VIEW __view_sys_spatial_indexes AS
        SELECT object_id, name, index_id, 4 AS type, 'SPATIAL' AS type_desc,
               0 AS is_unique, 1 AS data_space_id, 2 AS spatial_index_type,
               'GEOMETRY_GRID' AS spatial_index_type_desc, 'GEOMETRY_GRID' AS tessellation_scheme
        FROM __sys_indexes
        WHERE UPPER(COALESCE(filter_definition, '')) = 'SPATIAL' OR LOWER(name) LIKE 'spidx%';

        DROP VIEW IF EXISTS __view_sys_spatial_index_tessellations;
        CREATE VIEW __view_sys_spatial_index_tessellations AS
        SELECT object_id, index_id, 'GEOMETRY_GRID' AS tessellation_scheme,
               0.0 AS bounding_box_xmin, 0.0 AS bounding_box_ymin,
               100.0 AS bounding_box_xmax, 100.0 AS bounding_box_ymax,
               16 AS cells_per_object
        FROM __sys_indexes
        WHERE UPPER(COALESCE(filter_definition, '')) = 'SPATIAL' OR LOWER(name) LIKE 'spidx%';

        DROP VIEW IF EXISTS __view_sys_xml_indexes;
        CREATE VIEW __view_sys_xml_indexes AS
        SELECT object_id, name, index_id, 3 AS type, 'XML' AS type_desc,
               is_unique, 1 AS data_space_id, is_disabled,
               CAST(NULL AS TEXT) AS secondary_type, CAST(NULL AS TEXT) AS secondary_type_desc
        FROM __sys_indexes WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_syscolumns;
        CREATE VIEW __view_sys_syscolumns AS
        SELECT c.name AS name, c.object_id AS id, c.system_type_id AS xtype,
               0 AS typestat, c.system_type_id AS xusertype, c.max_length AS length,
               c.precision AS xprec, c.scale AS xscale, c.column_id AS colid,
               0 AS xoffset, 0 AS colstat, 0 AS cdefault, 0 AS domain,
               c.column_id AS colorder, c.is_nullable AS isnullable
        FROM __sys_columns c;

        DROP VIEW IF EXISTS __view_sys_sysforeignkeys;
        CREATE VIEW __view_sys_sysforeignkeys AS
        SELECT f.object_id AS constid, f.parent_object_id AS fkeyid, f.referenced_object_id AS rkeyid,
               fc.parent_column_id AS fkey, fc.referenced_column_id AS rkey, fc.constraint_column_id AS keyno
        FROM __sys_fks f
        JOIN __sys_fk_columns fc ON fc.constraint_object_id = f.object_id;

        DROP VIEW IF EXISTS __view_sys_sysindexes;
        CREATE VIEW __view_sys_sysindexes AS
        SELECT t.object_id AS id, 0 AS status, 0 AS indid, 0 AS minlen,
               0 AS keycnt, 1 AS groupid, 0 AS dpages, 0 AS reserved,
               0 AS used, 0 AS rowcnt, 0 AS rowmodctr, CAST(NULL AS TEXT) AS name
        FROM __sys_tables t
        WHERE NOT EXISTS (
            SELECT 1 FROM __sys_indexes i WHERE i.object_id = t.object_id AND i.index_id = 1
        )
        UNION ALL
        SELECT object_id AS id, 0 AS status, index_id AS indid, 0 AS minlen,
               1 AS keycnt, 1 AS groupid, 0 AS dpages, 0 AS reserved,
               0 AS used, 0 AS rowcnt, 0 AS rowmodctr, name
        FROM __sys_indexes;

        DROP VIEW IF EXISTS __view_sys_systypes;
        CREATE VIEW __view_sys_systypes AS
        SELECT name, system_type_id AS xtype, CASE WHEN is_nullable = 1 THEN 0 ELSE 1 END AS status,
               user_type_id AS xusertype, max_length AS length, precision AS xprec,
               scale AS xscale, 0 AS tdefault, 0 AS domain, 4 AS uid,
               user_type_id AS usertype, is_nullable AS allownulls, system_type_id AS type
        FROM __sys_types;

        DROP VIEW IF EXISTS __view_sys_syscharsets;
        CREATE VIEW __view_sys_syscharsets AS
        SELECT 1001 AS type, 1 AS id, 0 AS csid, 0 AS status,
               'iso_1' AS name, 'ISO 8859-1 (Latin-1)' AS description,
               CAST(NULL AS BLOB) AS binarydefinition,
               CAST(NULL AS BLOB) AS definition;

        DROP VIEW IF EXISTS __view_sys_fulltext_index_columns;
        CREATE VIEW __view_sys_fulltext_index_columns AS
        SELECT object_id, 1 AS column_id, CAST(NULL AS INTEGER) AS type_column_id,
               1033 AS language_id, 0 AS statistical_semantics
        FROM __sys_fulltext_indexes;

        DROP VIEW IF EXISTS __view_sys_fulltext_languages;
        CREATE VIEW __view_sys_fulltext_languages AS
        SELECT 1033 AS lcid, 'English' AS name;

        DROP VIEW IF EXISTS __view_sys_fulltext_stoplists;
        CREATE VIEW __view_sys_fulltext_stoplists AS
        SELECT 0 AS stoplist_id, '' AS name, CAST(NULL AS TEXT) AS create_date,
               CAST(NULL AS TEXT) AS modify_date, 1 AS principal_id
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_numbered_procedures;
        CREATE VIEW __view_sys_numbered_procedures AS
        SELECT object_id, 1 AS procedure_number, definition
        FROM __sys_modules WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_user_token;
        CREATE VIEW __view_sys_user_token AS
        SELECT principal_id, X'01' AS sid, name, type_desc AS type, 'GRANT OR DENY' AS usage
        FROM __sys_principals
        WHERE LOWER(name) = LOWER(tsql_user_name()) OR is_fixed_role = 1;

        DROP VIEW IF EXISTS __view_sys_availability_groups;
        CREATE VIEW __view_sys_availability_groups AS
        SELECT CAST(NULL AS BLOB) AS group_id, CAST(NULL AS TEXT) AS name,
               0 AS failure_condition_level, 30000 AS health_check_timeout,
               2 AS automated_backup_preference, 'SECONDARY' AS automated_backup_preference_desc
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_availability_replicas;
        CREATE VIEW __view_sys_availability_replicas AS
        SELECT CAST(NULL AS BLOB) AS replica_id, CAST(NULL AS BLOB) AS group_id,
               0 AS replica_metadata_id, CAST(NULL AS TEXT) AS replica_server_name,
               0 AS availability_mode, 'ASYNCHRONOUS_COMMIT' AS availability_mode_desc,
               1 AS failover_mode, 'MANUAL' AS failover_mode_desc
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_database_mirroring;
        CREATE VIEW __view_sys_database_mirroring AS
        SELECT database_id,
               CAST(NULL AS BLOB) AS mirroring_guid,
               CAST(NULL AS INTEGER) AS mirroring_state,
               CAST(NULL AS TEXT) AS mirroring_state_desc,
               CAST(NULL AS INTEGER) AS mirroring_role,
               CAST(NULL AS TEXT) AS mirroring_role_desc,
               CAST(NULL AS INTEGER) AS mirroring_role_sequence,
               CAST(NULL AS INTEGER) AS mirroring_safety_level,
               CAST(NULL AS TEXT) AS mirroring_safety_level_desc,
               CAST(NULL AS INTEGER) AS mirroring_safety_sequence,
               CAST(NULL AS TEXT) AS mirroring_partner_name,
               CAST(NULL AS TEXT) AS mirroring_partner_instance,
               CAST(NULL AS TEXT) AS mirroring_witness_name,
               CAST(NULL AS INTEGER) AS mirroring_witness_state,
               CAST(NULL AS TEXT) AS mirroring_witness_state_desc,
               CAST(NULL AS TEXT) AS mirroring_failover_lsn,
               CAST(NULL AS INTEGER) AS mirroring_connection_timeout,
               CAST(NULL AS INTEGER) AS mirroring_redo_queue,
               CAST(NULL AS TEXT) AS mirroring_redo_queue_type,
               CAST(NULL AS TEXT) AS mirroring_end_of_log_lsn,
               CAST(NULL AS TEXT) AS mirroring_replication_lsn
        FROM __sys_databases_cache;

        DROP VIEW IF EXISTS __view_sys_database_recovery_status;
        CREATE VIEW __view_sys_database_recovery_status AS
        SELECT database_id, CAST(NULL AS BLOB) AS database_guid,
               CAST(NULL AS BLOB) AS family_guid, 0 AS last_log_backup_lsn,
               CAST(NULL AS BLOB) AS recovery_fork_guid, 0 AS fork_point_lsn
        FROM __sys_databases_cache;

        DROP VIEW IF EXISTS __view_sys_destination_data_spaces;
        CREATE VIEW __view_sys_destination_data_spaces AS
        SELECT data_space_id AS partition_scheme_id, 1 AS destination_id, 1 AS data_space_id
        FROM __sys_partition_schemes;

        DROP VIEW IF EXISTS __view_sys_dm_hadr_cluster;
        CREATE VIEW __view_sys_dm_hadr_cluster AS
        SELECT '' AS cluster_name, 0 AS quorum_type, 'NODE_MAJORITY' AS quorum_type_desc,
               0 AS quorum_state, 'NORMAL_QUORUM' AS quorum_state_desc
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_assembly_modules;
        CREATE VIEW __view_sys_assembly_modules AS
        SELECT 0 AS object_id, 0 AS assembly_id, '' AS assembly_class,
               '' AS assembly_method, 0 AS null_on_null_input, 1 AS execute_as_principal_id
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_assembly_types;
        CREATE VIEW __view_sys_assembly_types AS
        SELECT 'geometry' AS name, 240 AS system_type_id, 129 AS user_type_id,
               4 AS schema_id, CAST(NULL AS INTEGER) AS principal_id,
               -1 AS max_length, 0 AS precision, 0 AS scale,
               CAST(NULL AS TEXT) AS collation_name,
               1 AS is_nullable, 0 AS is_user_defined, 1 AS is_assembly_type,
               0 AS default_object_id, 0 AS rule_object_id,
               CAST(NULL AS INTEGER) AS assembly_id,
               CAST(NULL AS TEXT) AS assembly_class,
               CAST(NULL AS INTEGER) AS is_binary_ordered,
               CAST(NULL AS INTEGER) AS is_fixed_length,
               CAST(NULL AS TEXT) AS prog_id,
               CAST(NULL AS TEXT) AS assembly_qualified_name,
               0 AS is_table_type
        UNION ALL
        SELECT 'geography' AS name, 240 AS system_type_id, 130 AS user_type_id,
               4 AS schema_id, CAST(NULL AS INTEGER) AS principal_id,
               -1 AS max_length, 0 AS precision, 0 AS scale,
               CAST(NULL AS TEXT) AS collation_name,
               1 AS is_nullable, 0 AS is_user_defined, 1 AS is_assembly_type,
               0 AS default_object_id, 0 AS rule_object_id,
               CAST(NULL AS INTEGER) AS assembly_id,
               CAST(NULL AS TEXT) AS assembly_class,
               CAST(NULL AS INTEGER) AS is_binary_ordered,
               CAST(NULL AS INTEGER) AS is_fixed_length,
               CAST(NULL AS TEXT) AS prog_id,
               CAST(NULL AS TEXT) AS assembly_qualified_name,
               0 AS is_table_type;

        DROP VIEW IF EXISTS __view_sys_database_filestream_options;
        CREATE VIEW __view_sys_database_filestream_options AS
        SELECT 0 AS database_id, '' AS directory_name,
               0 AS non_transacted_access, 'OFF' AS non_transacted_access_desc
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_filetables;
        CREATE VIEW __view_sys_filetables AS
        SELECT 0 AS object_id, 0 AS is_enabled, '' AS directory_name,
               0 AS filename_collation_id, '' AS filename_collation_name
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_filetable_system_defined_objects;
        CREATE VIEW __view_sys_filetable_system_defined_objects AS
        SELECT 0 AS object_id, 0 AS parent_object_id
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_registered_search_property_lists;
        CREATE VIEW __view_sys_registered_search_property_lists AS
        SELECT 0 AS property_list_id, '' AS name, CAST(NULL AS TEXT) AS create_date,
               CAST(NULL AS TEXT) AS modify_date, 1 AS principal_id
        WHERE 0 = 1;

        DROP VIEW IF EXISTS __view_sys_selective_xml_index_paths;
        CREATE VIEW __view_sys_selective_xml_index_paths AS
        SELECT 0 AS object_id, 0 AS index_id, 0 AS path_id, '' AS path, '' AS name,
               0 AS path_type, '' AS path_type_desc, 0 AS xml_component_id,
               '' AS xquery_type_description, 0 AS is_xquery_type_inferred,
               0 AS xquery_max_length, 0 AS is_xquery_max_length_inferred, 0 AS is_node
        WHERE 0 = 1;
        "#,
        )
        .map_err(|e| SqlError::internal(format!("Failed to initialize catalog: {e}")))?;

        seed_sys_types(conn)?;
        seed_time_zones(conn)?;
        seed_principals(conn)?;
        Ok(())
    })();
    match res {
        Ok(()) => conn
            .execute_batch("COMMIT;")
            .map_err(|e| SqlError::internal(format!("Failed to commit catalog init: {e}"))),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(e)
        }
    }
}

fn seed_sys_types(conn: &Connection) -> Result<(), SqlError> {
    let types: &[(&str, i32, i32, i16, u8, u8)] = &[
        ("bit", 104, 104, 1, 1, 0),
        ("tinyint", 48, 48, 1, 3, 0),
        ("smallint", 52, 52, 2, 5, 0),
        ("int", 56, 56, 4, 10, 0),
        ("bigint", 127, 127, 8, 19, 0),
        ("real", 59, 59, 4, 24, 0),
        ("float", 62, 62, 8, 53, 0),
        ("decimal", 106, 106, 17, 38, 0),
        ("numeric", 108, 108, 17, 38, 0),
        ("money", 60, 60, 8, 19, 4),
        ("smallmoney", 122, 122, 4, 10, 4),
        ("char", 175, 175, 8000, 0, 0),
        ("varchar", 167, 167, 8000, 0, 0),
        ("text", 35, 35, 16, 0, 0),
        ("nchar", 239, 239, 8000, 0, 0),
        ("nvarchar", 231, 231, 8000, 0, 0),
        ("ntext", 99, 99, 16, 0, 0),
        ("sysname", 231, 256, 256, 0, 0),
        ("binary", 173, 173, 8000, 0, 0),
        ("varbinary", 165, 165, 8000, 0, 0),
        ("image", 34, 34, 16, 0, 0),
        ("uniqueidentifier", 36, 36, 16, 0, 0),
        ("date", 40, 40, 3, 10, 0),
        ("time", 41, 41, 5, 16, 7),
        ("smalldatetime", 58, 58, 4, 16, 0),
        ("datetime", 61, 61, 8, 23, 3),
        ("datetime2", 42, 42, 8, 27, 7),
        ("datetimeoffset", 43, 43, 10, 34, 7),
        ("timestamp", 189, 189, 8, 0, 0),
        ("xml", 241, 241, -1, 0, 0),
        ("sql_variant", 98, 98, 8016, 0, 0),
        ("hierarchyid", 240, 128, 892, 0, 0),
        ("geometry", 240, 129, -1, 0, 0),
        ("geography", 240, 130, -1, 0, 0),
    ];
    for (name, sys_id, user_id, len, prec, scale) in types {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_types (name, system_type_id, user_type_id, max_length, precision, scale) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![name, sys_id, user_id, len, prec, scale],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn sync_databases_cache(
    conn: &Connection,
    dbs: &[(i64, String, String, i32)],
) -> Result<(), SqlError> {
    if let Ok(mut stmt) = conn.prepare(
        "SELECT database_id, name, create_date, compatibility_level FROM __sys_databases_cache ORDER BY database_id",
    ) && let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i32>(3)?,
        ))
    }) {
        let mut cur = Vec::with_capacity(dbs.len());
        let mut ok = true;
        for row in rows {
            match row {
                Ok(r) => cur.push(r),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut want = dbs.to_vec();
            cur.sort();
            want.sort();
            if cur == want {
                return Ok(());
            }
        }
    }

    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let res = (|| -> Result<(), SqlError> {
        conn.execute("DELETE FROM __sys_databases_cache", [])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        for (id, name, created, compat) in dbs {
            conn.execute(
                "INSERT INTO __sys_databases_cache (database_id, name, create_date, compatibility_level) VALUES (?1, ?2, ?3, ?4)",
                params![id, name, created, compat],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => conn
            .execute_batch("COMMIT;")
            .map_err(|e| SqlError::internal(e.to_string())),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(e)
        }
    }
}

pub fn sync_server_principals_cache(
    conn: &Connection,
    rows: &[(i64, String, i64, String, String)],
) -> Result<(), SqlError> {
    if let Ok(mut stmt) = conn.prepare(
        "SELECT principal_id, name, is_disabled, default_database_name, COALESCE(create_date, '') FROM __sys_server_principals_cache ORDER BY principal_id",
    ) && let Ok(existing) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    }) {
        let mut cur = Vec::with_capacity(rows.len());
        let mut ok = true;
        for row in existing {
            match row {
                Ok(r) => cur.push(r),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut want = rows.to_vec();
            cur.sort();
            want.sort();
            if cur == want {
                return Ok(());
            }
        }
    }

    let managed_tx = conn.is_autocommit();
    if managed_tx {
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    let res = (|| -> Result<(), SqlError> {
        conn.execute("DELETE FROM __sys_server_principals_cache", [])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        for (pid, name, is_disabled, default_db, create_date) in rows {
            conn.execute(
                "INSERT INTO __sys_server_principals_cache (principal_id, name, type, type_desc, is_disabled, create_date, modify_date, default_database_name, default_language_name, is_fixed_role) VALUES (?1, ?2, 'S', 'SQL_LOGIN', ?3, ?4, ?4, ?5, 'us_english', 0)",
                params![pid, name, is_disabled, create_date, default_db],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    })();
    if managed_tx {
        match res {
            Ok(()) => conn
                .execute_batch("COMMIT;")
                .map_err(|e| SqlError::internal(e.to_string())),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    } else {
        res
    }
}

pub fn sync_messages_cache(
    conn: &Connection,
    msgs: &[(i32, i32, i32, bool, String)],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_messages_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for (id, lang, sev, is_log, txt) in msgs {
        conn.execute(
            "INSERT INTO __sys_messages_cache (message_id, language_id, severity, is_event_logged, text) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, lang, sev, i32::from(*is_log), txt],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

/// Row tuple for `sys.configurations` (`configuration_id`, `name`, `value`,
/// `minimum`, `maximum`, `value_in_use`, `description`, `is_dynamic`, `is_advanced`).
pub type ConfigurationRow = (i32, String, i32, i32, i32, i32, String, bool, bool);

pub fn sync_configs_cache(
    conn: &Connection,
    cfgs: &[ConfigurationRow],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_configs_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for (id, name, val, mn, mx, vu, desc, dyn_f, adv_f) in cfgs {
        conn.execute(
            "INSERT INTO __sys_configs_cache (configuration_id, name, value, minimum, maximum, value_in_use, description, is_dynamic, is_advanced) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![id, name, val, mn, mx, vu, desc, i32::from(*dyn_f), i32::from(*adv_f)],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn sync_syslogins_cache(
    conn: &Connection,
    logins: &[(i32, String, String, String, Vec<u8>)],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_syslogins_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for (id, name, ddb, cd, sid) in logins {
        conn.execute(
            "INSERT INTO __sys_syslogins_cache (principal_id, name, dbname, create_date, sid) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, name, ddb, cd, sid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn sync_server_role_members_cache(
    conn: &Connection,
    members: &[(i32, i32, String, String)],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_server_role_members_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for (rid, mid, _, _) in members {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_server_role_members_cache (role_principal_id, member_principal_id) VALUES (?1, ?2)",
            params![rid, mid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn sync_dm_tran_locks_cache(
    conn: &Connection,
    db_id: i64,
    locks: &[(u64, String, i64, Option<String>, &'static str)],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_dm_tran_locks_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for (sess_id, _db_name, oid, row_key, mode) in locks {
        let rtype = if row_key.is_some() { "KEY" } else { "OBJECT" };
        let rdesc = row_key.as_deref().unwrap_or("");
        conn.execute(
            "INSERT INTO __sys_dm_tran_locks_cache (resource_type, resource_database_id, resource_associated_entity_id, resource_description, request_mode, request_type, request_status, request_session_id) VALUES (?1, ?2, ?3, ?4, ?5, 'LOCK', 'GRANT', ?6)",
            params![rtype, db_id, oid, rdesc, mode, *sess_id as i64],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn sync_dm_hadr_replica_states_cache(
    conn: &Connection,
    db_ids: &[i64],
    is_primary: bool,
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_dm_hadr_replica_states_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for db_id in db_ids {
        conn.execute(
            "INSERT INTO __sys_dm_hadr_replica_states_cache (database_id, is_local, synchronization_state, synchronization_state_desc, synchronization_health, synchronization_health_desc, is_primary_replica) VALUES (?1, 1, 2, 'SYNCHRONIZED', 2, 'HEALTHY', ?2)",
            params![db_id, i32::from(is_primary)],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub type ServerCacheRow = (i64, String, String, String, String, Option<String>, bool);

pub fn sync_servers_cache(conn: &Connection, servers: &[ServerCacheRow]) -> Result<(), SqlError> {
    if let Ok(mut stmt) = conn.prepare(
        "SELECT server_id, name, product, provider, data_source, catalog, is_linked FROM __sys_servers_cache ORDER BY server_id",
    ) && let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, i64>(6)? != 0,
        ))
    }) {
        let mut cur = Vec::with_capacity(servers.len());
        let mut ok = true;
        for row in rows {
            match row {
                Ok(r) => cur.push(r),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut want = servers.to_vec();
            cur.sort();
            want.sort();
            if cur == want {
                return Ok(());
            }
        }
    }

    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let res = (|| -> Result<(), SqlError> {
        conn.execute("DELETE FROM __sys_servers_cache", [])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        for (id, name, product, provider, data_source, catalog, is_linked) in servers {
            conn.execute(
                "INSERT INTO __sys_servers_cache (server_id, name, product, provider, data_source, catalog, is_linked, is_data_access_enabled) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
                params![id, name, product, provider, data_source, catalog, if *is_linked { 1i64 } else { 0i64 }],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => conn
            .execute_batch("COMMIT;")
            .map_err(|e| SqlError::internal(e.to_string())),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(e)
        }
    }
}

pub fn sync_linked_logins_cache(
    conn: &Connection,
    rows: &[(i64, i64, bool, Option<String>)],
) -> Result<(), SqlError> {
    if let Ok(mut stmt) = conn.prepare(
        "SELECT server_id, local_principal_id, uses_self_credential, remote_name FROM __sys_linked_logins_cache ORDER BY server_id, local_principal_id",
    ) && let Ok(existing) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)? != 0,
            r.get::<_, Option<String>>(3)?,
        ))
    }) {
        let mut cur = Vec::with_capacity(rows.len());
        let mut ok = true;
        for row in existing {
            match row {
                Ok(r) => cur.push(r),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut want = rows.to_vec();
            cur.sort();
            want.sort();
            if cur == want {
                return Ok(());
            }
        }
    }

    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let res = (|| -> Result<(), SqlError> {
        conn.execute("DELETE FROM __sys_linked_logins_cache", [])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        for (server_id, local_pid, uses_self, rmt_name) in rows {
            conn.execute(
                "INSERT INTO __sys_linked_logins_cache (server_id, local_principal_id, uses_self_credential, remote_name, modify_date) VALUES (?1, ?2, ?3, ?4, datetime('now'))",
                params![server_id, local_pid, if *uses_self { 1i64 } else { 0i64 }, rmt_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => conn
            .execute_batch("COMMIT;")
            .map_err(|e| SqlError::internal(e.to_string())),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(e)
        }
    }
}

pub fn ensure_schema(conn: &Connection, schema_name: &str) -> Result<i64, SqlError> {
    if let Some(id) = conn
        .query_row(
            "SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_name],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
    {
        return Ok(id);
    }
    let next_id: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(schema_id), 4) + 1 FROM __sys_schemas",
            [],
            |r| r.get(0),
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO __sys_schemas (schema_id, name) VALUES (?1, ?2)",
        params![next_id, schema_name],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(next_id)
}

pub fn find_table(
    conn: &Connection,
    schema_name: &str,
    table_name: &str,
) -> Result<Option<TableMeta>, SqlError> {
    let row: Option<(i64, i64, String, String, String, String)> = {
        let mut stmt = conn
            .prepare_cached(
                r#"
            SELECT t.object_id, t.schema_id, s.name, t.name, t.physical_name, COALESCE(t.filegroup, 'PRIMARY')
            FROM __sys_tables t
            JOIN __sys_schemas s ON s.schema_id = t.schema_id
            WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
              AND t.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
            "#,
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        stmt.query_row(params![schema_name, table_name], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
    };

    let Some((object_id, schema_id, schema_name, table_name, physical_name, filegroup)) = row else {
        return Ok(None);
    };

    let columns = load_columns(conn, object_id)?;
    Ok(Some(TableMeta {
        object_id,
        schema_id,
        schema_name,
        table_name,
        physical_name,
        filegroup,
        columns,
    }))
}

pub fn load_columns(conn: &Connection, object_id: i64) -> Result<Vec<ColumnCatalogMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            r#"
            SELECT column_id, name, type_spec, is_nullable, is_identity,
                   identity_seed, identity_increment, is_primary_key,
                   is_computed, default_expr, collation_name, masking_function
            FROM __sys_columns
            WHERE object_id = ?1
            ORDER BY column_id ASC
            "#,
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let rows = stmt
        .query_map(params![object_id], |r| {
            let type_spec: String = r.get(2)?;
            let sql_type = SqlType::deserialize_spec(&type_spec).unwrap_or(SqlType::NVarChar(None));
            Ok(ColumnCatalogMeta {
                column_id: r.get(0)?,
                name: r.get(1)?,
                sql_type,
                nullable: r.get::<_, i64>(3)? != 0,
                is_identity: r.get::<_, i64>(4)? != 0,
                identity_seed: r.get(5)?,
                identity_increment: r.get(6)?,
                is_primary_key: r.get::<_, i64>(7)? != 0,
                is_computed: r.get::<_, i64>(8)? != 0,
                default_expr: r.get(9)?,
                collation_name: r.get(10)?,
                masking_function: r.get(11)?,
            })
        })
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}

pub fn load_table_indexes(conn: &Connection, object_id: i64) -> Result<Vec<IndexMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            r#"
            SELECT index_id, name, is_unique, is_primary_key, columns_json
            FROM __sys_indexes
            WHERE object_id = ?1
            ORDER BY index_id ASC
            "#,
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let rows = stmt
        .query_map(params![object_id], |r| {
            let cols_raw: String = r.get(4)?;
            let trimmed = cols_raw.trim();
            let cols: Vec<String> = if trimmed.starts_with('[') {
                serde_json::from_str(trimmed).unwrap_or_default()
            } else {
                trimmed
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            Ok(IndexMeta {
                object_id,
                index_id: r.get(0)?,
                name: r.get(1)?,
                is_unique: r.get::<_, i64>(2)? != 0,
                is_primary_key: r.get::<_, i64>(3)? != 0,
                columns: cols,
            })
        })
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}

pub fn upsert_module(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    object_type: &str,
    definition: &str,
    or_alter: bool,
) -> Result<i64, SqlError> {
    let schema_id = ensure_schema(conn, schema_name)?;
    let existing: Option<(i64, String)> = conn
        .query_row(
            "SELECT object_id, object_type FROM __sys_modules WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    if let Some((oid, existing_ty)) = existing {
        if !or_alter || existing_ty != object_type {
            return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
        }
        conn.execute(
            "UPDATE __sys_modules SET definition = ?1, modify_date = ?2 WHERE object_id = ?3",
            params![definition, now, oid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(oid);
    }

    // Check table collision
    if find_table(conn, schema_name, name)?.is_some() {
        return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
    }

    conn.execute(
        "INSERT INTO __sys_modules (schema_id, name, object_type, definition, create_date, modify_date) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![schema_id, name, object_type, definition, now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(conn.last_insert_rowid())
}

pub fn find_module(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    expected_type: Option<&str>,
) -> Result<Option<ModuleMeta>, SqlError> {
    let row: Option<(i64, i64, String, String, String, String)> = {
        let mut stmt = conn
            .prepare_cached(
                r#"
            SELECT m.object_id, m.schema_id, s.name, m.name, m.object_type, m.definition
            FROM __sys_modules m
            JOIN __sys_schemas s ON s.schema_id = m.schema_id
            WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
              AND m.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
            "#,
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        stmt.query_row(params![schema_name, name], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
    };

    let Some((object_id, schema_id, sname, mname, object_type, definition)) = row else {
        return Ok(None);
    };
    if let Some(exp) = expected_type
        && !object_type.eq_ignore_ascii_case(exp)
    {
        return Ok(None);
    }
    Ok(Some(ModuleMeta {
        object_id,
        schema_id,
        schema_name: sname,
        name: mname,
        object_type,
        definition,
    }))
}

pub fn drop_module(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    expected_type: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    if let Some(m) = find_module(conn, schema_name, name, Some(expected_type))? {
        conn.execute(
            "DELETE FROM __sys_modules WHERE object_id = ?1",
            params![m.object_id],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(());
    }
    if if_exists {
        return Ok(());
    }
    let kind_word = match expected_type {
        "P" => "procedure",
        "FN" | "IF" | "TF" => "function",
        "V" => "view",
        "TR" => "trigger",
        _ => "object",
    };
    let display = if schema_name.eq_ignore_ascii_case("dbo") {
        name.to_string()
    } else {
        format!("{schema_name}.{name}")
    };
    Err(SqlError::new(
        3701,
        11,
        5,
        format!("Cannot drop the {kind_word} '{display}', because it does not exist or you do not have permission."),
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_trigger(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    parent_object_id: i64,
    on_insert: bool,
    on_update: bool,
    on_delete: bool,
    is_instead_of: bool,
    definition: &str,
    or_alter: bool,
) -> Result<i64, SqlError> {
    upsert_trigger_with_scope(
        conn,
        schema_name,
        name,
        parent_object_id,
        1,
        &[],
        on_insert,
        on_update,
        on_delete,
        is_instead_of,
        definition,
        or_alter,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_trigger_with_scope(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    parent_object_id: i64,
    parent_class: i32,
    ddl_events: &[String],
    on_insert: bool,
    on_update: bool,
    on_delete: bool,
    is_instead_of: bool,
    definition: &str,
    or_alter: bool,
) -> Result<i64, SqlError> {
    let oid = upsert_module(conn, schema_name, name, "TR", definition, or_alter)?;
    let ddl_joined = ddl_events.join(",");
    conn.execute(
        r#"
        INSERT INTO __sys_triggers (object_id, parent_object_id, on_insert, on_update, on_delete, is_instead_of, is_disabled, parent_class, ddl_events)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8)
        ON CONFLICT(object_id) DO UPDATE SET
            parent_object_id = excluded.parent_object_id,
            on_insert = excluded.on_insert,
            on_update = excluded.on_update,
            on_delete = excluded.on_delete,
            is_instead_of = excluded.is_instead_of,
            parent_class = excluded.parent_class,
            ddl_events = excluded.ddl_events
        "#,
        params![
            oid,
            parent_object_id,
            if on_insert { 1 } else { 0 },
            if on_update { 1 } else { 0 },
            if on_delete { 1 } else { 0 },
            if is_instead_of { 1 } else { 0 },
            parent_class,
            ddl_joined,
        ],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(oid)
}

pub fn set_trigger_disabled(
    conn: &Connection,
    schema_name: &str,
    name: Option<&str>,
    parent_object_id: Option<i64>,
    parent_class: i32,
    disabled: bool,
) -> Result<usize, SqlError> {
    let val = if disabled { 1i32 } else { 0i32 };
    if let Some(trig_name) = name {
        let changed = conn
            .execute(
                r#"
                UPDATE __sys_triggers
                SET is_disabled = ?1
                WHERE parent_class = ?2
                  AND (?3 IS NULL OR parent_object_id = ?3)
                  AND object_id IN (
                      SELECT m.object_id FROM __sys_modules m
                      JOIN __sys_schemas s ON s.schema_id = m.schema_id
                      WHERE m.object_type = 'TR'
                        AND s.name = ?4 COLLATE SQL_Latin1_General_CP1_CI_AS
                        AND m.name = ?5 COLLATE SQL_Latin1_General_CP1_CI_AS
                  )
                "#,
                params![val, parent_class, parent_object_id, schema_name, trig_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(changed);
    }
    let changed = conn
        .execute(
            r#"
            UPDATE __sys_triggers
            SET is_disabled = ?1
            WHERE parent_class = ?2
              AND (?3 IS NULL OR parent_object_id = ?3)
            "#,
            params![val, parent_class, parent_object_id],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(changed)
}

pub fn drop_trigger(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    if let Some(m) = find_module(conn, schema_name, name, Some("TR"))? {
        conn.execute("DELETE FROM __sys_triggers WHERE object_id = ?1", params![m.object_id])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        conn.execute("DELETE FROM __sys_modules WHERE object_id = ?1", params![m.object_id])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(());
    }
    if if_exists {
        return Ok(());
    }
    Err(SqlError::invalid_object(&format!("{schema_name}.{name}")))
}

fn map_trigger_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TriggerMeta> {
    let ddl_raw: String = r.get(11)?;
    let ddl_events = ddl_raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    Ok(TriggerMeta {
        object_id: r.get(0)?,
        schema_name: r.get(1)?,
        name: r.get(2)?,
        parent_object_id: r.get(3)?,
        on_insert: r.get::<_, i64>(4)? != 0,
        on_update: r.get::<_, i64>(5)? != 0,
        on_delete: r.get::<_, i64>(6)? != 0,
        is_instead_of: r.get::<_, i64>(7)? != 0,
        definition: r.get(8)?,
        is_disabled: r.get::<_, i64>(9)? != 0,
        parent_class: r.get::<_, i64>(10)? as i32,
        ddl_events,
    })
}

pub fn find_triggers_for_table(
    conn: &Connection,
    parent_object_id: i64,
) -> Result<Vec<TriggerMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            r#"
            SELECT m.object_id, s.name, m.name, t.parent_object_id,
                   t.on_insert, t.on_update, t.on_delete, t.is_instead_of, m.definition,
                   t.is_disabled, t.parent_class, t.ddl_events
            FROM __sys_triggers t
            JOIN __sys_modules m ON m.object_id = t.object_id
            JOIN __sys_schemas s ON s.schema_id = m.schema_id
            WHERE t.parent_object_id = ?1 AND t.parent_class = 1
            ORDER BY m.object_id ASC
            "#,
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let rows = stmt
        .query_map(params![parent_object_id], map_trigger_row)
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}

pub fn find_ddl_triggers(
    conn: &Connection,
    parent_class: i32,
) -> Result<Vec<TriggerMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            r#"
            SELECT m.object_id, s.name, m.name, t.parent_object_id,
                   t.on_insert, t.on_update, t.on_delete, t.is_instead_of, m.definition,
                   t.is_disabled, t.parent_class, t.ddl_events
            FROM __sys_triggers t
            JOIN __sys_modules m ON m.object_id = t.object_id
            JOIN __sys_schemas s ON s.schema_id = m.schema_id
            WHERE t.parent_class = ?1 AND t.is_disabled = 0
            ORDER BY m.object_id ASC
            "#,
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let rows = stmt
        .query_map(params![parent_class], map_trigger_row)
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}

pub fn record_check_constraint(
    conn: &Connection,
    parent_object_id: i64,
    parent_column_id: i32,
    name: &str,
    definition: &str,
) -> Result<(), SqlError> {
    conn.execute(
        "INSERT INTO __sys_check_constraints (parent_object_id, parent_column_id, name, definition) VALUES (?1, ?2, ?3, ?4)",
        params![parent_object_id, parent_column_id, name, definition],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn upsert_module_parameters(
    conn: &Connection,
    object_id: i64,
    params_meta: &[ParamCatalogMeta],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_parameters WHERE object_id = ?1", params![object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for p in params_meta {
        conn.execute(
            r#"
            INSERT INTO __sys_parameters (
                object_id, parameter_id, name, system_type_id, max_length, precision, scale, is_output, is_readonly, has_default_value
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            "#,
            params![
                object_id,
                p.parameter_id,
                p.name,
                p.system_type_id,
                p.max_length,
                p.precision as i32,
                p.scale as i32,
                if p.is_output { 1 } else { 0 },
                if p.is_readonly { 1 } else { 0 },
                if p.has_default_value { 1 } else { 0 },
            ],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn create_table_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    columns_json: &str,
) -> Result<i64, SqlError> {
    let schema_id = ensure_schema(conn, schema_name)?;
    let exists: Option<i64> = conn
        .query_row(
            "SELECT type_table_object_id FROM __sys_table_types WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if exists.is_some() {
        return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
    }
    conn.execute(
        "INSERT INTO __sys_table_types (schema_id, name, columns_json) VALUES (?1, ?2, ?3)",
        params![schema_id, name, columns_json],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(conn.last_insert_rowid())
}

pub fn find_table_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
) -> Result<Option<(i64, String)>, SqlError> {
    conn.query_row(
        r#"
        SELECT tt.type_table_object_id, tt.columns_json
        FROM __sys_table_types tt
        JOIN __sys_schemas s ON s.schema_id = tt.schema_id
        WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
          AND tt.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
        "#,
        params![schema_name, name],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(|e| SqlError::internal(e.to_string()))
}

pub fn drop_table_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    if let Some((oid, _)) = find_table_type(conn, schema_name, name)? {
        conn.execute(
            "DELETE FROM __sys_table_types WHERE type_table_object_id = ?1",
            params![oid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(());
    }
    if if_exists {
        return Ok(());
    }
    Err(SqlError::invalid_object(&format!("{schema_name}.{name}")))
}

#[derive(Debug, Clone)]
pub struct AliasTypeMeta {
    pub user_type_id: i64,
    pub schema_id: i64,
    pub schema_name: String,
    pub name: String,
    pub base_type: SqlType,
    pub nullable: bool,
}

fn type_prec_scale(ty: &SqlType) -> (i32, i32) {
    match ty {
        SqlType::Decimal { precision, scale } => (*precision as i32, *scale as i32),
        SqlType::Money => (19, 4),
        SqlType::SmallMoney => (10, 4),
        SqlType::Int => (10, 0),
        SqlType::BigInt => (19, 0),
        SqlType::SmallInt => (5, 0),
        SqlType::TinyInt => (3, 0),
        SqlType::Bit => (1, 0),
        SqlType::Float => (53, 0),
        SqlType::Real => (24, 0),
        SqlType::Date => (10, 0),
        SqlType::Time(s) => (16, *s as i32),
        SqlType::DateTime => (23, 3),
        SqlType::SmallDateTime => (16, 0),
        SqlType::DateTime2(s) => (27, *s as i32),
        SqlType::DateTimeOffset(s) => (34, *s as i32),
        _ => (0, 0),
    }
}

pub fn create_alias_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    base_type: &SqlType,
    nullable: bool,
) -> Result<i64, SqlError> {
    let (resolved_base, _) = resolve_sql_type_alias(conn, base_type)?;
    let schema_id = ensure_schema(conn, schema_name)?;
    let exists_alias: Option<i64> = conn
        .query_row(
            "SELECT user_type_id FROM __sys_alias_types WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let exists_table = find_table_type(conn, schema_name, name)?.is_some();
    if exists_alias.is_some() || exists_table {
        return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
    }
    let sys_id = resolved_base.system_type_id() as i64;
    let max_len = resolved_base.max_length_bytes() as i64;
    let (prec, scale) = type_prec_scale(&resolved_base);
    let base_spec = resolved_base.serialize_spec();
    conn.execute(
        "INSERT INTO __sys_alias_types (schema_id, name, system_type_id, base_type, max_length, precision, scale, is_nullable) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![schema_id, name, sys_id, base_spec, max_len, prec, scale, if nullable { 1i64 } else { 0i64 }],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(conn.last_insert_rowid())
}

pub fn find_alias_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
) -> Result<Option<AliasTypeMeta>, SqlError> {
    let row = conn
        .query_row(
            r#"
            SELECT at.user_type_id, at.schema_id, s.name, at.name, at.base_type, at.is_nullable
            FROM __sys_alias_types at
            JOIN __sys_schemas s ON s.schema_id = at.schema_id
            WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
              AND at.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
            "#,
            params![schema_name, name],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let Some((user_type_id, schema_id, sname, tname, spec, is_null)) = row else {
        return Ok(None);
    };
    let base_type = SqlType::deserialize_spec(&spec).unwrap_or(SqlType::NVarChar(None));
    Ok(Some(AliasTypeMeta {
        user_type_id,
        schema_id,
        schema_name: sname,
        name: tname,
        base_type,
        nullable: is_null != 0,
    }))
}

pub fn drop_alias_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
) -> Result<bool, SqlError> {
    if let Some(meta) = find_alias_type(conn, schema_name, name)? {
        conn.execute(
            "DELETE FROM __sys_alias_types WHERE user_type_id = ?1",
            params![meta.user_type_id],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(true);
    }
    Ok(false)
}

pub fn resolve_sql_type_alias(
    conn: &Connection,
    ty: &SqlType,
) -> Result<(SqlType, Option<bool>), SqlError> {
    let SqlType::UserDefined(raw_name) = ty else {
        return Ok((ty.clone(), None));
    };
    let (schema, tname) = if let Some((s, t)) = raw_name.split_once('.') {
        (s.trim(), t.trim())
    } else {
        ("dbo", raw_name.trim())
    };
    if let Some(meta) = find_alias_type(conn, schema, tname)? {
        return Ok((meta.base_type, Some(meta.nullable)));
    }
    if schema != "dbo"
        && let Some(meta) = find_alias_type(conn, "dbo", tname)?
    {
        return Ok((meta.base_type, Some(meta.nullable)));
    }
    Err(SqlError::new(
        2715,
        16,
        6,
        format!("Column, parameter, or variable: Cannot find data type {raw_name}."),
    ))
}

pub fn create_synonym(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    base_object_name: &str,
) -> Result<(), SqlError> {
    let schema_id = ensure_schema(conn, schema_name)?;
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    let exists: Option<i64> = conn
        .query_row(
            "SELECT object_id FROM __sys_synonyms WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if exists.is_some() {
        return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
    }
    conn.execute(
        "INSERT INTO __sys_synonyms (schema_id, name, base_object_name, create_date, modify_date) VALUES (?1, ?2, ?3, ?4, ?4)",
        params![schema_id, name, base_object_name, now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn find_synonym(
    conn: &Connection,
    schema_name: &str,
    name: &str,
) -> Result<Option<String>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            r#"
        SELECT sy.base_object_name
        FROM __sys_synonyms sy
        JOIN __sys_schemas s ON s.schema_id = sy.schema_id
        WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
          AND sy.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
        "#,
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    stmt.query_row(params![schema_name, name], |r| r.get(0))
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))
}

pub fn drop_synonym(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    let schema_id = ensure_schema(conn, schema_name)?;
    let n = conn
        .execute(
            "DELETE FROM __sys_synonyms WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if n == 0 && !if_exists {
        return Err(SqlError::invalid_object(&format!("{schema_name}.{name}")));
    }
    Ok(())
}

pub fn upsert_extended_property(
    conn: &Connection,
    class: i32,
    class_desc: &str,
    major_id: i64,
    minor_id: i64,
    name: &str,
    value: Option<&str>,
) -> Result<(), SqlError> {
    conn.execute(
        r#"
        INSERT INTO __sys_extended_properties (class, class_desc, major_id, minor_id, name, value)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(class, major_id, minor_id, name) DO UPDATE SET
            value = excluded.value,
            class_desc = excluded.class_desc
        "#,
        params![class, class_desc, major_id, minor_id, name, value],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn drop_extended_property(
    conn: &Connection,
    class: i32,
    major_id: i64,
    minor_id: i64,
    name: &str,
) -> Result<(), SqlError> {
    conn.execute(
        "DELETE FROM __sys_extended_properties WHERE class = ?1 AND major_id = ?2 AND minor_id = ?3 AND name = ?4 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![class, major_id, minor_id, name],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn create_fulltext_catalog(
    conn: &Connection,
    name: &str,
    is_default: bool,
) -> Result<i64, SqlError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT fulltext_catalog_id FROM __sys_fulltext_catalogs WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if exists.is_some() {
        return Err(SqlError::object_already_exists(name));
    }
    if is_default {
        conn.execute("UPDATE __sys_fulltext_catalogs SET is_default = 0", [])
            .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    conn.execute(
        "INSERT INTO __sys_fulltext_catalogs (name, is_default) VALUES (?1, ?2)",
        params![name, if is_default { 1 } else { 0 }],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(conn.last_insert_rowid())
}

pub fn drop_fulltext_catalog(conn: &Connection, name: &str) -> Result<(), SqlError> {
    let n = conn
        .execute(
            "DELETE FROM __sys_fulltext_catalogs WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if n == 0 {
        return Err(SqlError::invalid_object(name));
    }
    Ok(())
}

pub fn create_fulltext_index_meta(
    conn: &Connection,
    object_id: i64,
    unique_index_id: i32,
    catalog_name: Option<&str>,
    columns: &[String],
    fts_table_name: &str,
) -> Result<(), SqlError> {
    let cat_id: i64 = if let Some(cn) = catalog_name {
        conn.query_row(
            "SELECT fulltext_catalog_id FROM __sys_fulltext_catalogs WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![cn],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
        .ok_or_else(|| SqlError::invalid_object(cn))?
    } else {
        conn.query_row(
            "SELECT fulltext_catalog_id FROM __sys_fulltext_catalogs ORDER BY is_default DESC, fulltext_catalog_id ASC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
        .unwrap_or(1)
    };
    let cols_json = serde_json::to_string(columns).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT OR REPLACE INTO __sys_fulltext_indexes (object_id, unique_index_id, fulltext_catalog_id, columns_json, fts_table_name, is_enabled) VALUES (?1, ?2, ?3, ?4, ?5, 1)",
        params![object_id, unique_index_id, cat_id, cols_json, fts_table_name],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn find_fulltext_index(
    conn: &Connection,
    object_id: i64,
) -> Result<Option<FullTextIndexMeta>, SqlError> {
    let row: Option<(i32, i64, String, String)> = {
        let mut stmt = conn
            .prepare_cached(
                "SELECT unique_index_id, fulltext_catalog_id, columns_json, fts_table_name FROM __sys_fulltext_indexes WHERE object_id = ?1",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        stmt.query_row(params![object_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?
    };
    let Some((unique_index_id, fulltext_catalog_id, cols_json, fts_table_name)) = row else {
        return Ok(None);
    };
    let columns: Vec<String> = serde_json::from_str(&cols_json).unwrap_or_default();
    Ok(Some(FullTextIndexMeta {
        object_id,
        unique_index_id,
        fulltext_catalog_id,
        columns,
        fts_table_name,
    }))
}

pub fn drop_fulltext_index_meta(conn: &Connection, object_id: i64) -> Result<(), SqlError> {
    conn.execute(
        "DELETE FROM __sys_fulltext_indexes WHERE object_id = ?1",
        params![object_id],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct TemporalMeta {
    pub object_id: i64,
    pub start_col: String,
    pub end_col: String,
    pub history_object_id: i64,
    pub history_physical_name: String,
    pub enabled: bool,
}

fn seed_time_zones(conn: &Connection) -> Result<(), SqlError> {
    for tz in crate::tz::WINDOWS_TIME_ZONES {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_time_zone_info (name, current_utc_offset, is_currently_dst) VALUES (?1, ?2, 0)",
            params![tz.name, tz.current_utc_offset],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn upsert_temporal_meta(
    conn: &Connection,
    object_id: i64,
    start_col: &str,
    end_col: &str,
    history_object_id: i64,
    history_physical_name: &str,
    enabled: bool,
) -> Result<(), SqlError> {
    conn.execute(
        "INSERT OR REPLACE INTO __sys_temporal_tables (object_id, start_col, end_col, history_object_id, history_physical_name, enabled) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            object_id,
            start_col,
            end_col,
            history_object_id,
            history_physical_name,
            if enabled { 1 } else { 0 }
        ],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn find_temporal_meta(conn: &Connection, object_id: i64) -> Result<Option<TemporalMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT start_col, end_col, history_object_id, history_physical_name, enabled FROM __sys_temporal_tables WHERE object_id = ?1",
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    stmt.query_row(params![object_id], |r| {
        Ok(TemporalMeta {
            object_id,
            start_col: r.get(0)?,
            end_col: r.get(1)?,
            history_object_id: r.get(2)?,
            history_physical_name: r.get(3)?,
            enabled: r.get::<_, i64>(4)? != 0,
        })
    })
    .optional()
    .map_err(|e| SqlError::internal(e.to_string()))
}

pub fn set_temporal_enabled(conn: &Connection, object_id: i64, enabled: bool) -> Result<(), SqlError> {
    conn.execute(
        "UPDATE __sys_temporal_tables SET enabled = ?1 WHERE object_id = ?2",
        params![if enabled { 1 } else { 0 }, object_id],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SecurityPolicyMeta {
    pub object_id: i64,
    pub schema_id: i64,
    pub name: String,
    pub predicate_func: String,
    pub predicate_arg_col: String,
    pub target_object_id: i64,
}

fn seed_principals(conn: &Connection) -> Result<(), SqlError> {
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    let defaults: &[(i64, &str, &str, &str, &str, i64)] = &[
        (0, "public", "R", "DATABASE_ROLE", "dbo", 1),
        (1, "dbo", "S", "SQL_USER", "dbo", 0),
        (2, "guest", "S", "SQL_USER", "guest", 0),
        (16384, "db_owner", "R", "DATABASE_ROLE", "dbo", 1),
        (16385, "db_accessadmin", "R", "DATABASE_ROLE", "dbo", 1),
        (16386, "db_securityadmin", "R", "DATABASE_ROLE", "dbo", 1),
        (16387, "db_ddladmin", "R", "DATABASE_ROLE", "dbo", 1),
        (16389, "db_backupoperator", "R", "DATABASE_ROLE", "dbo", 1),
        (16390, "db_datareader", "R", "DATABASE_ROLE", "dbo", 1),
        (16391, "db_datawriter", "R", "DATABASE_ROLE", "dbo", 1),
        (16392, "db_denydatareader", "R", "DATABASE_ROLE", "dbo", 1),
        (16393, "db_denydatawriter", "R", "DATABASE_ROLE", "dbo", 1),
    ];
    for (pid, name, ty, desc, def_sch, fixed) in defaults {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_principals (principal_id, name, type, type_desc, default_schema_name, create_date, is_fixed_role) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![pid, name, ty, desc, def_sch, now, fixed],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn find_active_rls_policies(
    conn: &Connection,
    target_object_id: i64,
) -> Result<Vec<SecurityPolicyMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT object_id, schema_id, name, predicate_func, predicate_arg_col, target_object_id FROM __sys_security_policies WHERE target_object_id = ?1 AND is_enabled = 1",
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let rows = stmt
        .query_map(params![target_object_id], |r| {
            Ok(SecurityPolicyMeta {
                object_id: r.get(0)?,
                schema_id: r.get(1)?,
                name: r.get(2)?,
                predicate_func: r.get(3)?,
                predicate_arg_col: r.get(4)?,
                target_object_id: r.get(5)?,
            })
        })
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}

pub fn initialize_msdb_agent_tables(conn: &Connection) -> Result<(), SqlError> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS "dbo__sysjobs" (
            "job_id" BLOB PRIMARY KEY,
            "name" TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            "enabled" INTEGER NOT NULL DEFAULT 1,
            "description" TEXT NULL,
            "date_created" TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS "dbo__sysjobsteps" (
            "job_id" BLOB NOT NULL,
            "step_id" INTEGER NOT NULL,
            "step_name" TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            "subsystem" TEXT NOT NULL DEFAULT 'TSQL',
            "command" TEXT NOT NULL DEFAULT '',
            "database_name" TEXT NOT NULL DEFAULT 'master',
            PRIMARY KEY ("job_id", "step_id")
        );
        CREATE TABLE IF NOT EXISTS "dbo__sysschedules" (
            "schedule_id" INTEGER PRIMARY KEY AUTOINCREMENT,
            "name" TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            "enabled" INTEGER NOT NULL DEFAULT 1,
            "freq_type" INTEGER NOT NULL DEFAULT 4,
            "freq_interval" INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS "dbo__sysjobschedules" (
            "schedule_id" INTEGER NOT NULL,
            "job_id" BLOB NOT NULL,
            PRIMARY KEY ("schedule_id", "job_id")
        );
        CREATE TABLE IF NOT EXISTS "dbo__sysjobhistory" (
            "instance_id" INTEGER PRIMARY KEY AUTOINCREMENT,
            "job_id" BLOB NOT NULL,
            "step_id" INTEGER NOT NULL,
            "step_name" TEXT NOT NULL,
            "run_status" INTEGER NOT NULL,
            "message" TEXT NOT NULL,
            "run_date" INTEGER NOT NULL,
            "run_time" INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS "dbo__syspolicy_configuration" (
            "name" TEXT PRIMARY KEY COLLATE SQL_Latin1_General_CP1_CI_AS,
            "current_value" INTEGER NULL
        );
        INSERT OR IGNORE INTO "dbo__syspolicy_configuration" ("name", "current_value")
        VALUES ('Enabled', 0), ('HistoryRetentionInDays', 0), ('LogOnSuccess', 0);
        CREATE TABLE IF NOT EXISTS "dbo__syspolicy_system_health_state" (
            "health_state_id" INTEGER NOT NULL,
            "policy_id" INTEGER NOT NULL,
            "last_run_date" TEXT NOT NULL,
            "target_query_expression_with_id" TEXT NOT NULL,
            "target_query_expression" TEXT NOT NULL,
            "result" INTEGER NOT NULL
        );
        "#,
    )
    .map_err(|e| SqlError::internal(format!("Failed to initialize msdb agent tables: {e}")))?;

    let dbo_id = ensure_schema(conn, "dbo")?;
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();

    type ColDef<'a> = (&'a str, &'a str, i32, i16, bool, bool);
    let defs: &[(&str, &str, &[ColDef<'_>])] = &[
        (
            "sysjobs",
            "dbo__sysjobs",
            &[
                ("job_id", "UNIQUEIDENTIFIER", 36, 16, false, true),
                ("name", "NVARCHAR(128)", 231, 256, false, false),
                ("enabled", "TINYINT", 48, 1, false, false),
                ("description", "NVARCHAR(512)", 231, 1024, true, false),
                ("date_created", "DATETIME", 61, 8, false, false),
            ],
        ),
        (
            "sysjobsteps",
            "dbo__sysjobsteps",
            &[
                ("job_id", "UNIQUEIDENTIFIER", 36, 16, false, true),
                ("step_id", "INT", 56, 4, false, true),
                ("step_name", "NVARCHAR(128)", 231, 256, false, false),
                ("subsystem", "NVARCHAR(40)", 231, 80, false, false),
                ("command", "NVARCHAR(MAX)", 231, -1, false, false),
                ("database_name", "NVARCHAR(128)", 231, 256, false, false),
            ],
        ),
        (
            "sysschedules",
            "dbo__sysschedules",
            &[
                ("schedule_id", "INT", 56, 4, false, true),
                ("name", "NVARCHAR(128)", 231, 256, false, false),
                ("enabled", "INT", 56, 4, false, false),
                ("freq_type", "INT", 56, 4, false, false),
                ("freq_interval", "INT", 56, 4, false, false),
            ],
        ),
        (
            "sysjobschedules",
            "dbo__sysjobschedules",
            &[
                ("schedule_id", "INT", 56, 4, false, true),
                ("job_id", "UNIQUEIDENTIFIER", 36, 16, false, true),
            ],
        ),
        (
            "sysjobhistory",
            "dbo__sysjobhistory",
            &[
                ("instance_id", "INT", 56, 4, false, true),
                ("job_id", "UNIQUEIDENTIFIER", 36, 16, false, false),
                ("step_id", "INT", 56, 4, false, false),
                ("step_name", "NVARCHAR(128)", 231, 256, false, false),
                ("run_status", "INT", 56, 4, false, false),
                ("message", "NVARCHAR(MAX)", 231, -1, false, false),
                ("run_date", "INT", 56, 4, false, false),
                ("run_time", "INT", 56, 4, false, false),
            ],
        ),
        (
            "syspolicy_configuration",
            "dbo__syspolicy_configuration",
            &[
                ("name", "VARCHAR(128)", 167, 128, false, true),
                ("current_value", "SQL_VARIANT", 98, 8016, true, false),
            ],
        ),
        (
            "syspolicy_system_health_state",
            "dbo__syspolicy_system_health_state",
            &[
                ("health_state_id", "BIGINT", 127, 8, false, false),
                ("policy_id", "INT", 56, 4, false, false),
                ("last_run_date", "DATETIME", 61, 8, false, false),
                ("target_query_expression_with_id", "NVARCHAR(4000)", 231, 8000, false, false),
                ("target_query_expression", "NVARCHAR(4000)", 231, 8000, false, false),
                ("result", "BIT", 104, 1, false, false),
            ],
        ),
    ];

    for (tbl_name, phys_name, cols) in defs {
        if find_table(conn, "dbo", tbl_name)?.is_some() {
            continue;
        }
        conn.execute(
            "INSERT INTO __sys_tables (schema_id, name, physical_name, create_date, modify_date, is_user_table) VALUES (?1, ?2, ?3, ?4, ?4, 1)",
            params![dbo_id, tbl_name, phys_name, now],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        let oid = conn.last_insert_rowid();
        for (idx, (cname, spec, sys_id, max_len, is_null, is_pk)) in cols.iter().enumerate() {
            conn.execute(
                r#"
                INSERT INTO __sys_columns (
                    object_id, column_id, name, type_spec, system_type_id, max_length,
                    precision, scale, is_nullable, is_identity, is_primary_key
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7, 0, ?8)
                "#,
                params![
                    oid,
                    (idx + 1) as i32,
                    cname,
                    spec,
                    sys_id,
                    max_len,
                    if *is_null { 1 } else { 0 },
                    if *is_pk { 1 } else { 0 },
                ],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
    }
    Ok(())
}

/// Resolve virtual catalog views (`sys.*` and `INFORMATION_SCHEMA.*`).
pub fn resolve_system_view(schema: &str, name: &str) -> Option<(&'static str, Vec<ColumnCatalogMeta>)> {
    let s_upper = schema.to_ascii_uppercase();
    let n_upper = name.to_ascii_uppercase();
    match (s_upper.as_str(), n_upper.as_str()) {
        ("SYS", "TABLES") => Some((
            "__view_sys_tables",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "type", SqlType::Char(2), false),
                sys_col(6, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "create_date", SqlType::DateTime, false),
                sys_col(8, "modify_date", SqlType::DateTime, false),
                sys_col(9, "is_ms_shipped", SqlType::Bit, false),
            ],
        )),
        ("SYS", "OBJECTS") | ("SYS", "ALL_OBJECTS") | ("SYS", "SYSTEM_OBJECTS") => Some((
            "__view_sys_objects",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "type", SqlType::Char(2), false),
                sys_col(6, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "create_date", SqlType::DateTime, false),
                sys_col(8, "modify_date", SqlType::DateTime, false),
                sys_col(9, "is_ms_shipped", SqlType::Bit, false),
            ],
        )),
        ("SYS", "SCHEMAS") => Some((
            "__view_sys_schemas",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "schema_id", SqlType::Int, false),
                sys_col(3, "principal_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "COLUMNS") | ("SYS", "ALL_COLUMNS") | ("SYS", "SYSTEM_COLUMNS") => Some((
            "__view_sys_columns",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "column_id", SqlType::Int, false),
                sys_col(4, "system_type_id", SqlType::TinyInt, false),
                sys_col(5, "user_type_id", SqlType::Int, false),
                sys_col(6, "max_length", SqlType::SmallInt, false),
                sys_col(7, "precision", SqlType::TinyInt, false),
                sys_col(8, "scale", SqlType::TinyInt, false),
                sys_col(9, "collation_name", SqlType::NVarChar(Some(128)), true),
                sys_col(10, "is_nullable", SqlType::Bit, true),
                sys_col(11, "is_identity", SqlType::Bit, false),
                sys_col(12, "is_computed", SqlType::Bit, false),
                sys_col(13, "default_object_id", SqlType::Int, false),
                sys_col(14, "encryption_type", SqlType::Int, true),
                sys_col(15, "encryption_type_desc", SqlType::NVarChar(Some(64)), true),
                sys_col(16, "encryption_algorithm_name", SqlType::NVarChar(Some(128)), true),
                sys_col(17, "column_encryption_key_id", SqlType::Int, true),
            ],
        )),
        ("SYS", "TYPES") => Some((
            "__view_sys_types",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "system_type_id", SqlType::TinyInt, false),
                sys_col(3, "user_type_id", SqlType::Int, false),
                sys_col(4, "schema_id", SqlType::Int, false),
                sys_col(5, "principal_id", SqlType::Int, true),
                sys_col(6, "max_length", SqlType::SmallInt, false),
                sys_col(7, "precision", SqlType::TinyInt, false),
                sys_col(8, "scale", SqlType::TinyInt, false),
                sys_col(9, "collation_name", SqlType::NVarChar(Some(128)), true),
                sys_col(10, "is_nullable", SqlType::Bit, true),
                sys_col(11, "is_user_defined", SqlType::Bit, false),
                sys_col(12, "is_assembly_type", SqlType::Bit, false),
                sys_col(13, "default_object_id", SqlType::Int, false),
                sys_col(14, "rule_object_id", SqlType::Int, false),
                sys_col(15, "is_table_type", SqlType::Bit, false),
            ],
        )),
        ("SYS", "INDEXES") => Some((
            "__view_sys_indexes",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "index_id", SqlType::Int, false),
                sys_col(4, "type", SqlType::TinyInt, false),
                sys_col(5, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(6, "is_unique", SqlType::Bit, true),
                sys_col(7, "is_primary_key", SqlType::Bit, true),
                sys_col(8, "is_unique_constraint", SqlType::Bit, true),
                sys_col(9, "has_filter", SqlType::Bit, false),
                sys_col(10, "filter_definition", SqlType::NVarChar(None), true),
                sys_col(11, "is_disabled", SqlType::Bit, false),
            ],
        )),
        ("SYS", "STATS") => Some((
            "__view_sys_stats",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "stats_id", SqlType::Int, false),
                sys_col(4, "auto_created", SqlType::Bit, true),
                sys_col(5, "user_created", SqlType::Bit, true),
                sys_col(6, "no_recompute", SqlType::Bit, true),
            ],
        )),
        ("SYS", "FOREIGN_KEYS") => Some((
            "__view_sys_foreign_keys",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "parent_object_id", SqlType::Int, false),
                sys_col(4, "referenced_object_id", SqlType::Int, false),
                sys_col(5, "delete_referential_action", SqlType::TinyInt, true),
                sys_col(6, "update_referential_action", SqlType::TinyInt, true),
                sys_col(7, "schema_id", SqlType::Int, false),
                sys_col(8, "is_disabled", SqlType::Bit, false),
                sys_col(9, "is_not_trusted", SqlType::Bit, false),
            ],
        )),
        ("SYS", "DATABASES") => Some((
            "__view_sys_databases",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "database_id", SqlType::Int, false),
                sys_col(3, "create_date", SqlType::DateTime, false),
                sys_col(4, "collation_name", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "compatibility_level", SqlType::TinyInt, false),
                sys_col(6, "owner_sid", SqlType::VarBinary(Some(85)), true),
                sys_col(7, "user_access", SqlType::TinyInt, true),
                sys_col(8, "user_access_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(9, "is_read_only", SqlType::Bit, true),
                sys_col(10, "is_auto_close_on", SqlType::Bit, false),
                sys_col(11, "is_auto_shrink_on", SqlType::Bit, true),
                sys_col(12, "state", SqlType::TinyInt, true),
                sys_col(13, "state_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(14, "is_cleanly_shutdown", SqlType::Bit, true),
                sys_col(15, "is_supplemental_logging_enabled", SqlType::Bit, true),
                sys_col(16, "snapshot_isolation_state", SqlType::TinyInt, true),
                sys_col(17, "snapshot_isolation_state_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(18, "is_read_committed_snapshot_on", SqlType::Bit, true),
                sys_col(19, "recovery_model", SqlType::TinyInt, true),
                sys_col(20, "recovery_model_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(21, "page_verify_option", SqlType::TinyInt, true),
                sys_col(22, "page_verify_option_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(23, "is_auto_create_stats_on", SqlType::Bit, true),
                sys_col(24, "is_auto_create_stats_incremental_on", SqlType::Bit, true),
                sys_col(25, "is_auto_update_stats_on", SqlType::Bit, true),
                sys_col(26, "is_auto_update_stats_async_on", SqlType::Bit, true),
                sys_col(27, "is_ansi_null_default_on", SqlType::Bit, true),
                sys_col(28, "is_ansi_nulls_on", SqlType::Bit, true),
                sys_col(29, "is_ansi_padding_on", SqlType::Bit, true),
                sys_col(30, "is_ansi_warnings_on", SqlType::Bit, true),
                sys_col(31, "is_arithabort_on", SqlType::Bit, true),
                sys_col(32, "is_concat_null_yields_null_on", SqlType::Bit, true),
                sys_col(33, "is_numeric_roundabort_on", SqlType::Bit, true),
                sys_col(34, "is_quoted_identifier_on", SqlType::Bit, true),
                sys_col(35, "is_recursive_triggers_on", SqlType::Bit, true),
                sys_col(36, "is_cursor_close_on_commit_on", SqlType::Bit, true),
                sys_col(37, "is_local_cursor_default", SqlType::Bit, true),
                sys_col(38, "is_fulltext_enabled", SqlType::Bit, true),
                sys_col(39, "is_trustworthy_on", SqlType::Bit, true),
                sys_col(40, "is_db_chaining_on", SqlType::Bit, true),
                sys_col(41, "is_parameterization_forced", SqlType::Bit, true),
                sys_col(42, "is_master_key_encrypted_by_server", SqlType::Bit, false),
                sys_col(43, "is_query_store_on", SqlType::Bit, true),
                sys_col(44, "is_published", SqlType::Bit, false),
                sys_col(45, "is_subscribed", SqlType::Bit, false),
                sys_col(46, "is_merge_published", SqlType::Bit, false),
                sys_col(47, "is_distributor", SqlType::Bit, false),
                sys_col(48, "is_sync_with_backup", SqlType::Bit, false),
                sys_col(49, "service_broker_guid", SqlType::UniqueIdentifier, true),
                sys_col(50, "is_broker_enabled", SqlType::Bit, false),
                sys_col(51, "log_reuse_wait", SqlType::TinyInt, true),
                sys_col(52, "log_reuse_wait_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(53, "is_date_correlation_on", SqlType::Bit, false),
                sys_col(54, "is_cdc_enabled", SqlType::Bit, false),
                sys_col(55, "is_encrypted", SqlType::Bit, true),
                sys_col(56, "is_honor_broker_priority_on", SqlType::Bit, true),
                sys_col(57, "replica_id", SqlType::UniqueIdentifier, true),
                sys_col(58, "group_database_id", SqlType::UniqueIdentifier, true),
                sys_col(59, "resource_pool_id", SqlType::Int, true),
                sys_col(60, "default_language_lcid", SqlType::SmallInt, true),
                sys_col(61, "default_language_name", SqlType::NVarChar(Some(128)), true),
                sys_col(62, "default_fulltext_language_lcid", SqlType::Int, true),
                sys_col(63, "default_fulltext_language_name", SqlType::NVarChar(Some(128)), true),
                sys_col(64, "is_nested_triggers_on", SqlType::Bit, true),
                sys_col(65, "is_transform_noise_words_on", SqlType::Bit, true),
                sys_col(66, "two_digit_year_cutoff", SqlType::SmallInt, true),
                sys_col(67, "containment", SqlType::TinyInt, true),
                sys_col(68, "containment_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(69, "target_recovery_time_in_seconds", SqlType::Int, true),
                sys_col(70, "delayed_durability", SqlType::Int, true),
                sys_col(71, "delayed_durability_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(72, "is_memory_optimized_elevate_to_snapshot_on", SqlType::Bit, true),
                sys_col(73, "is_federation_member", SqlType::Bit, true),
                sys_col(74, "is_remote_data_archive_enabled", SqlType::Bit, true),
                sys_col(75, "is_mixed_page_allocation_on", SqlType::Bit, true),
                sys_col(76, "is_temporal_history_retention_enabled", SqlType::Bit, true),
                sys_col(77, "catalog_collation_type", SqlType::Int, false),
                sys_col(78, "catalog_collation_type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(79, "physical_database_name", SqlType::NVarChar(Some(128)), true),
                sys_col(80, "is_result_set_caching_on", SqlType::Bit, true),
                sys_col(81, "is_accelerated_database_recovery_on", SqlType::Bit, true),
                sys_col(82, "is_tempdb_spill_to_remote_store", SqlType::Bit, true),
                sys_col(83, "is_stale_page_detection_on", SqlType::Bit, true),
                sys_col(84, "is_memory_optimized_enabled", SqlType::Bit, true),
                sys_col(85, "is_ledger_on", SqlType::Bit, true),
            ],
        )),
        ("SYS", "SYSLANGUAGES") | ("DBO", "SYSLANGUAGES") => Some((
            "__view_sys_syslanguages",
            vec![
                sys_col(1, "langid", SqlType::SmallInt, false),
                sys_col(2, "dateformat", SqlType::NChar(3), false),
                sys_col(3, "datefirst", SqlType::TinyInt, false),
                sys_col(4, "upgrade", SqlType::Int, false),
                sys_col(5, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(6, "alias", SqlType::NVarChar(Some(128)), false),
                sys_col(7, "months", SqlType::NVarChar(Some(372)), true),
                sys_col(8, "shortmonths", SqlType::NVarChar(Some(132)), true),
                sys_col(9, "days", SqlType::NVarChar(Some(217)), true),
                sys_col(10, "lcid", SqlType::Int, false),
                sys_col(11, "msglangid", SqlType::SmallInt, false),
            ],
        )),
        ("SYS", "INDEX_COLUMNS") => Some((
            "__view_sys_index_columns",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "index_id", SqlType::Int, false),
                sys_col(3, "index_column_id", SqlType::Int, false),
                sys_col(4, "column_id", SqlType::Int, false),
                sys_col(5, "key_ordinal", SqlType::TinyInt, false),
                sys_col(6, "is_descending_key", SqlType::Bit, true),
                sys_col(7, "is_included_column", SqlType::Bit, true),
            ],
        )),
        ("SYS", "FOREIGN_KEY_COLUMNS") => Some((
            "__view_sys_foreign_key_columns",
            vec![
                sys_col(1, "constraint_object_id", SqlType::Int, false),
                sys_col(2, "constraint_column_id", SqlType::Int, false),
                sys_col(3, "parent_object_id", SqlType::Int, false),
                sys_col(4, "parent_column_id", SqlType::Int, false),
                sys_col(5, "referenced_object_id", SqlType::Int, false),
                sys_col(6, "referenced_column_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "DEFAULT_CONSTRAINTS") => Some((
            "__view_sys_default_constraints",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "parent_column_id", SqlType::Int, false),
                sys_col(6, "definition", SqlType::NVarChar(None), true),
            ],
        )),
        ("SYS", "PROCEDURES") => Some((
            "__view_sys_procedures",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "type", SqlType::Char(2), false),
                sys_col(6, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "create_date", SqlType::DateTime, false),
                sys_col(8, "modify_date", SqlType::DateTime, false),
                sys_col(9, "is_ms_shipped", SqlType::Bit, false),
            ],
        )),
        ("SYS", "VIEWS") | ("SYS", "ALL_VIEWS") => Some((
            "__view_sys_views",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "principal_id", SqlType::Int, true),
                sys_col(6, "type", SqlType::Char(2), false),
                sys_col(7, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(8, "create_date", SqlType::DateTime, false),
                sys_col(9, "modify_date", SqlType::DateTime, false),
                sys_col(10, "is_ms_shipped", SqlType::Bit, false),
                sys_col(11, "is_published", SqlType::Bit, false),
                sys_col(12, "is_schema_published", SqlType::Bit, false),
                sys_col(13, "is_replicated", SqlType::Bit, true),
                sys_col(14, "has_replication_filter", SqlType::Bit, true),
                sys_col(15, "has_opaque_metadata", SqlType::Bit, false),
                sys_col(16, "has_unchecked_assembly_data", SqlType::Bit, false),
                sys_col(17, "with_check_option", SqlType::Bit, false),
                sys_col(18, "is_date_correlation_view", SqlType::Bit, false),
                sys_col(19, "is_tracked_by_cdc", SqlType::Bit, true),
                sys_col(20, "has_snapshot", SqlType::Bit, true),
                sys_col(21, "ledger_view_type", SqlType::TinyInt, true),
                sys_col(22, "ledger_view_type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(23, "is_dropped_ledger_view", SqlType::Bit, true),
            ],
        )),
        ("SYS", "SQL_MODULES") | ("SYS", "ALL_SQL_MODULES") => Some((
            "__view_sys_sql_modules",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "definition", SqlType::NVarChar(None), true),
                sys_col(3, "uses_ansi_nulls", SqlType::Bit, true),
                sys_col(4, "uses_quoted_identifier", SqlType::Bit, true),
                sys_col(5, "is_schema_bound", SqlType::Bit, true),
                sys_col(6, "uses_database_collation", SqlType::Bit, true),
                sys_col(7, "is_recompiled", SqlType::Bit, true),
                sys_col(8, "null_on_null_input", SqlType::Bit, true),
                sys_col(9, "execute_as_principal_id", SqlType::Int, true),
                sys_col(10, "uses_native_compilation", SqlType::Bit, true),
                sys_col(11, "inline_type", SqlType::Bit, true),
                sys_col(12, "is_inlineable", SqlType::Bit, true),
            ],
        )),
        ("SYS", "SYSCOMMENTS") | ("DBO", "SYSCOMMENTS") => Some((
            "__view_sys_syscomments",
            vec![
                sys_col(1, "id", SqlType::Int, false),
                sys_col(2, "number", SqlType::SmallInt, false),
                sys_col(3, "colid", SqlType::SmallInt, false),
                sys_col(4, "status", SqlType::SmallInt, false),
                sys_col(5, "ctext", SqlType::VarBinary(Some(8000)), true),
                sys_col(6, "texttype", SqlType::SmallInt, true),
                sys_col(7, "language", SqlType::SmallInt, true),
                sys_col(8, "encrypted", SqlType::Bit, false),
                sys_col(9, "compressed", SqlType::Bit, false),
                sys_col(10, "text", SqlType::NVarChar(None), true),
            ],
        )),
        ("SYS", "SYSOBJECTS") | ("DBO", "SYSOBJECTS") => Some((
            "__view_sys_sysobjects",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "id", SqlType::Int, false),
                sys_col(3, "xtype", SqlType::Char(2), false),
                sys_col(4, "uid", SqlType::SmallInt, true),
                sys_col(5, "info", SqlType::SmallInt, true),
                sys_col(6, "status", SqlType::Int, true),
                sys_col(7, "base_schema_ver", SqlType::Int, true),
                sys_col(8, "replinfo", SqlType::Int, true),
                sys_col(9, "parent_obj", SqlType::Int, false),
                sys_col(10, "crdate", SqlType::DateTime, false),
                sys_col(11, "ftcatid", SqlType::SmallInt, true),
                sys_col(12, "schema_ver", SqlType::Int, true),
                sys_col(13, "stats_schema_ver", SqlType::Int, true),
                sys_col(14, "type", SqlType::Char(2), true),
                sys_col(15, "userstat", SqlType::SmallInt, true),
                sys_col(16, "sysstat", SqlType::SmallInt, true),
                sys_col(17, "indexdel", SqlType::SmallInt, true),
                sys_col(18, "refdate", SqlType::DateTime, false),
                sys_col(19, "version", SqlType::Int, true),
                sys_col(20, "deltrig", SqlType::Int, true),
                sys_col(21, "instrig", SqlType::Int, true),
                sys_col(22, "updtrig", SqlType::Int, true),
                sys_col(23, "seltrig", SqlType::Int, true),
                sys_col(24, "category", SqlType::Int, true),
                sys_col(25, "cache", SqlType::SmallInt, true),
            ],
        )),
        ("SYS", "DATABASE_PRINCIPALS") => Some((
            "__view_sys_database_principals",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "principal_id", SqlType::Int, false),
                sys_col(3, "type", SqlType::Char(1), false),
                sys_col(4, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(5, "default_schema_name", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "create_date", SqlType::DateTime, false),
                sys_col(7, "is_fixed_role", SqlType::Bit, false),
                sys_col(8, "sid", SqlType::VarBinary(Some(85)), true),
            ],
        )),
        ("SYS", "SQL_LOGINS") => Some((
            "__view_sys_sql_logins",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "principal_id", SqlType::Int, false),
                sys_col(3, "is_disabled", SqlType::Bit, true),
                sys_col(4, "default_database_name", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("INFORMATION_SCHEMA", "TABLE_CONSTRAINTS") => Some((
            "__view_info_table_constraints",
            vec![
                sys_col(1, "CONSTRAINT_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "CONSTRAINT_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "CONSTRAINT_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(7, "CONSTRAINT_TYPE", SqlType::VarChar(Some(11)), true),
                sys_col(8, "IS_DEFERRABLE", SqlType::VarChar(Some(2)), false),
                sys_col(9, "INITIALLY_DEFERRED", SqlType::VarChar(Some(2)), false),
            ],
        )),
        ("INFORMATION_SCHEMA", "KEY_COLUMN_USAGE") => Some((
            "__view_info_key_column_usage",
            vec![
                sys_col(1, "CONSTRAINT_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "CONSTRAINT_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "CONSTRAINT_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(7, "COLUMN_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(8, "ORDINAL_POSITION", SqlType::Int, true),
            ],
        )),
        ("INFORMATION_SCHEMA", "CONSTRAINT_COLUMN_USAGE") => Some((
            "__view_info_constraint_column_usage",
            vec![
                sys_col(1, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "COLUMN_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "CONSTRAINT_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "CONSTRAINT_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(7, "CONSTRAINT_NAME", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("INFORMATION_SCHEMA", "ROUTINES") => Some((
            "__view_info_routines",
            vec![
                sys_col(1, "SPECIFIC_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "SPECIFIC_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "SPECIFIC_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "ROUTINE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "ROUTINE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "ROUTINE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(7, "ROUTINE_TYPE", SqlType::NVarChar(Some(20)), true),
                sys_col(8, "ROUTINE_DEFINITION", SqlType::NVarChar(None), true),
                sys_col(9, "CREATED", SqlType::DateTime, true),
                sys_col(10, "LAST_ALTERED", SqlType::DateTime, true),
            ],
        )),
        ("INFORMATION_SCHEMA", "SCHEMATA") => Some((
            "__view_info_schemata",
            vec![
                sys_col(1, "CATALOG_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "SCHEMA_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "SCHEMA_OWNER", SqlType::NVarChar(Some(128)), true),
                sys_col(4, "DEFAULT_CHARACTER_SET_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "DEFAULT_CHARACTER_SET_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "DEFAULT_CHARACTER_SET_NAME", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("INFORMATION_SCHEMA", "TABLES") => Some((
            "__view_info_tables",
            vec![
                sys_col(1, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "TABLE_TYPE", SqlType::VarChar(Some(10)), true),
            ],
        )),
        ("INFORMATION_SCHEMA", "COLUMNS") => Some((
            "__view_info_columns",
            vec![
                sys_col(1, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "COLUMN_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "ORDINAL_POSITION", SqlType::Int, true),
                sys_col(6, "COLUMN_DEFAULT", SqlType::NVarChar(Some(4000)), true),
                sys_col(7, "IS_NULLABLE", SqlType::VarChar(Some(3)), true),
                sys_col(8, "DATA_TYPE", SqlType::NVarChar(Some(128)), true),
                sys_col(9, "CHARACTER_MAXIMUM_LENGTH", SqlType::Int, true),
                sys_col(10, "CHARACTER_OCTET_LENGTH", SqlType::Int, true),
                sys_col(11, "NUMERIC_PRECISION", SqlType::TinyInt, true),
                sys_col(12, "NUMERIC_PRECISION_RADIX", SqlType::SmallInt, true),
                sys_col(13, "NUMERIC_SCALE", SqlType::Int, true),
                sys_col(14, "DATETIME_PRECISION", SqlType::SmallInt, true),
                sys_col(15, "CHARACTER_SET_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(16, "CHARACTER_SET_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(17, "CHARACTER_SET_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(18, "COLLATION_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(19, "COLLATION_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(20, "COLLATION_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(21, "DOMAIN_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(22, "DOMAIN_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(23, "DOMAIN_NAME", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("SYS", "SEQUENCES") => Some((
            "__view_sys_sequences",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "type", SqlType::Char(2), false),
                sys_col(6, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "start_value", SqlType::BigInt, false),
                sys_col(8, "increment", SqlType::BigInt, false),
                sys_col(9, "minimum_value", SqlType::BigInt, true),
                sys_col(10, "maximum_value", SqlType::BigInt, true),
                sys_col(11, "is_cycling", SqlType::Bit, false),
                sys_col(12, "current_value", SqlType::BigInt, false),
            ],
        )),
        ("SYS", "KEY_CONSTRAINTS") => Some((
            "__view_sys_key_constraints",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "type", SqlType::Char(2), false),
                sys_col(6, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "unique_index_id", SqlType::Int, true),
            ],
        )),
        ("SYS", "CHECK_CONSTRAINTS") => Some((
            "__view_sys_check_constraints",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "parent_column_id", SqlType::Int, false),
                sys_col(6, "definition", SqlType::NVarChar(None), true),
                sys_col(7, "is_disabled", SqlType::Bit, false),
                sys_col(8, "is_not_trusted", SqlType::Bit, false),
            ],
        )),
        ("SYS", "PARTITION_FUNCTIONS") => Some((
            "__view_sys_partition_functions",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "function_id", SqlType::Int, false),
                sys_col(3, "type", SqlType::Char(2), false),
                sys_col(4, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(5, "fanout", SqlType::Int, false),
                sys_col(6, "boundary_value_on_right", SqlType::Bit, false),
            ],
        )),
        ("SYS", "PARTITION_RANGE_VALUES") => Some((
            "__view_sys_partition_range_values",
            vec![
                sys_col(1, "function_id", SqlType::Int, false),
                sys_col(2, "boundary_id", SqlType::Int, false),
                sys_col(3, "parameter_id", SqlType::Int, false),
                sys_col(4, "value", SqlType::NVarChar(None), true),
            ],
        )),
        ("SYS", "PARTITION_SCHEMES") => Some((
            "__view_sys_partition_schemes",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "data_space_id", SqlType::Int, false),
                sys_col(3, "type", SqlType::Char(2), false),
                sys_col(4, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(5, "function_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "TRIGGERS") => Some((
            "__view_sys_triggers",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "parent_class", SqlType::TinyInt, false),
                sys_col(4, "parent_class_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(5, "parent_id", SqlType::Int, false),
                sys_col(6, "type", SqlType::Char(2), false),
                sys_col(7, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(8, "is_instead_of_trigger", SqlType::Bit, false),
                sys_col(9, "is_disabled", SqlType::Bit, false),
                sys_col(10, "create_date", SqlType::DateTime, false),
                sys_col(11, "modify_date", SqlType::DateTime, false),
            ],
        )),
        ("SYS", "TRIGGER_EVENTS") => Some((
            "__view_sys_trigger_events",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "type", SqlType::Int, false),
                sys_col(3, "type_desc", SqlType::NVarChar(Some(60)), true),
            ],
        )),
        ("SYS", "PARAMETERS") => Some((
            "__view_sys_parameters",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "parameter_id", SqlType::Int, false),
                sys_col(4, "system_type_id", SqlType::TinyInt, false),
                sys_col(5, "user_type_id", SqlType::Int, false),
                sys_col(6, "max_length", SqlType::SmallInt, false),
                sys_col(7, "precision", SqlType::TinyInt, false),
                sys_col(8, "scale", SqlType::TinyInt, false),
                sys_col(9, "is_output", SqlType::Bit, false),
                sys_col(10, "is_cursor_ref", SqlType::Bit, false),
                sys_col(11, "has_default_value", SqlType::Bit, false),
                sys_col(12, "is_xml_document", SqlType::Bit, false),
                sys_col(13, "default_value", SqlType::SqlVariant, true),
                sys_col(14, "xml_collection_id", SqlType::Int, false),
                sys_col(15, "is_readonly", SqlType::Bit, false),
                sys_col(16, "is_nullable", SqlType::Bit, true),
                sys_col(17, "encryption_type", SqlType::Int, true),
                sys_col(18, "encryption_type_desc", SqlType::NVarChar(Some(64)), true),
                sys_col(19, "encryption_algorithm_name", SqlType::NVarChar(Some(128)), true),
                sys_col(20, "column_encryption_key_id", SqlType::Int, true),
                sys_col(21, "column_encryption_key_database_name", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("SYS", "IDENTITY_COLUMNS") => Some((
            "__view_sys_identity_columns",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "column_id", SqlType::Int, false),
                sys_col(4, "system_type_id", SqlType::TinyInt, false),
                sys_col(5, "user_type_id", SqlType::Int, false),
                sys_col(6, "max_length", SqlType::SmallInt, false),
                sys_col(7, "precision", SqlType::TinyInt, false),
                sys_col(8, "scale", SqlType::TinyInt, false),
                sys_col(9, "seed_value", SqlType::BigInt, true),
                sys_col(10, "increment_value", SqlType::BigInt, true),
                sys_col(11, "last_value", SqlType::BigInt, true),
            ],
        )),
        ("SYS", "COMPUTED_COLUMNS") => Some((
            "__view_sys_computed_columns",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "column_id", SqlType::Int, false),
                sys_col(4, "system_type_id", SqlType::TinyInt, false),
                sys_col(5, "user_type_id", SqlType::Int, false),
                sys_col(6, "definition", SqlType::NVarChar(None), true),
                sys_col(7, "is_persisted", SqlType::Bit, false),
            ],
        )),
        ("SYS", "TABLE_TYPES") => Some((
            "__view_sys_table_types",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "system_type_id", SqlType::TinyInt, false),
                sys_col(3, "user_type_id", SqlType::Int, false),
                sys_col(4, "schema_id", SqlType::Int, false),
                sys_col(5, "type_table_object_id", SqlType::Int, false),
                sys_col(6, "is_user_defined", SqlType::Bit, false),
                sys_col(7, "is_table_type", SqlType::Bit, false),
            ],
        )),
        ("SYS", "SYNONYMS") => Some((
            "__view_sys_synonyms",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "type", SqlType::Char(2), false),
                sys_col(6, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "base_object_name", SqlType::NVarChar(Some(1035)), true),
                sys_col(8, "create_date", SqlType::DateTime, false),
                sys_col(9, "modify_date", SqlType::DateTime, false),
            ],
        )),
        ("SYS", "EXTENDED_PROPERTIES") => Some((
            "__view_sys_extended_properties",
            vec![
                sys_col(1, "class", SqlType::TinyInt, false),
                sys_col(2, "class_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(3, "major_id", SqlType::Int, false),
                sys_col(4, "minor_id", SqlType::Int, false),
                sys_col(5, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(6, "value", SqlType::NVarChar(None), true),
            ],
        )),
        ("SYS", "PARTITIONS") => Some((
            "__view_sys_partitions",
            vec![
                sys_col(1, "partition_id", SqlType::BigInt, false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "index_id", SqlType::Int, false),
                sys_col(4, "partition_number", SqlType::Int, false),
                sys_col(5, "hobt_id", SqlType::BigInt, false),
                sys_col(6, "rows", SqlType::BigInt, true),
                sys_col(7, "filestream_filegroup_id", SqlType::SmallInt, false),
                sys_col(8, "data_compression", SqlType::TinyInt, false),
                sys_col(9, "data_compression_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(10, "xml_compression", SqlType::Bit, true),
                sys_col(11, "xml_compression_desc", SqlType::NVarChar(Some(60)), true),
            ],
        )),
        ("SYS", "ALLOCATION_UNITS") => Some((
            "__view_sys_allocation_units",
            vec![
                sys_col(1, "allocation_unit_id", SqlType::BigInt, false),
                sys_col(2, "type", SqlType::TinyInt, false),
                sys_col(3, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(4, "container_id", SqlType::BigInt, false),
                sys_col(5, "total_pages", SqlType::BigInt, false),
                sys_col(6, "used_pages", SqlType::BigInt, false),
                sys_col(7, "data_pages", SqlType::BigInt, false),
            ],
        )),
        ("SYS", "DATABASE_FILES") => Some((
            "__view_sys_database_files",
            vec![
                sys_col(1, "file_id", SqlType::Int, false),
                sys_col(2, "type", SqlType::TinyInt, false),
                sys_col(3, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(4, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(5, "physical_name", SqlType::NVarChar(Some(260)), false),
                sys_col(6, "state", SqlType::TinyInt, true),
                sys_col(7, "state_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(8, "size", SqlType::Int, false),
            ],
        )),
        ("SYS", "MASTER_FILES") => Some((
            "__view_sys_master_files",
            vec![
                sys_col(1, "database_id", SqlType::Int, false),
                sys_col(2, "file_id", SqlType::Int, false),
                sys_col(3, "type", SqlType::TinyInt, false),
                sys_col(4, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(5, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(6, "physical_name", SqlType::NVarChar(Some(260)), false),
                sys_col(7, "state", SqlType::TinyInt, true),
                sys_col(8, "state_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(9, "size", SqlType::Int, false),
            ],
        )),
        ("SYS", "SERVER_PRINCIPALS") => Some((
            "__view_sys_server_principals",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "principal_id", SqlType::Int, false),
                sys_col(3, "sid", SqlType::VarBinary(Some(85)), true),
                sys_col(4, "type", SqlType::Char(1), false),
                sys_col(5, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(6, "is_disabled", SqlType::Bit, true),
                sys_col(7, "create_date", SqlType::DateTime, true),
                sys_col(8, "modify_date", SqlType::DateTime, true),
                sys_col(9, "default_database_name", SqlType::NVarChar(Some(128)), true),
                sys_col(10, "default_language_name", SqlType::NVarChar(Some(128)), true),
                sys_col(11, "credential_id", SqlType::Int, true),
                sys_col(12, "owning_principal_id", SqlType::Int, true),
                sys_col(13, "is_fixed_role", SqlType::Bit, false),
            ],
        )),
        ("SYS", "SYSPROCESSES") | ("DBO", "SYSPROCESSES") => Some((
            "__view_sys_sysprocesses",
            vec![
                sys_col(1, "spid", SqlType::SmallInt, false),
                sys_col(2, "blocked", SqlType::SmallInt, false),
                sys_col(3, "dbid", SqlType::SmallInt, false),
                sys_col(4, "loginame", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "loginname", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "status", SqlType::NVarChar(Some(30)), true),
                sys_col(7, "cmd", SqlType::NVarChar(Some(16)), true),
                sys_col(8, "db_name", SqlType::NVarChar(Some(128)), true),
                sys_col(9, "hostname", SqlType::NChar(128), true),
                sys_col(10, "program_name", SqlType::NChar(128), true),
                sys_col(11, "nt_domain", SqlType::NChar(128), true),
                sys_col(12, "nt_username", SqlType::NChar(128), true),
                sys_col(13, "net_address", SqlType::NChar(12), true),
                sys_col(14, "net_library", SqlType::NChar(12), true),
                sys_col(15, "ecid", SqlType::SmallInt, false),
                sys_col(16, "kpid", SqlType::SmallInt, false),
                sys_col(17, "hostprocess", SqlType::NChar(10), true),
            ],
        )),
        ("SYS", "SPT_TABLECOLLATIONS_VIEW") | ("DBO", "SPT_TABLECOLLATIONS_VIEW") => Some((
            "__view_sys_spt_tablecollations_view",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "schema_id", SqlType::Int, false),
                sys_col(3, "colid", SqlType::Int, false),
                sys_col(4, "name", SqlType::VarChar(Some(128)), false),
                sys_col(5, "tds_collation_28", SqlType::Binary(5), true),
                sys_col(6, "tds_collation_90", SqlType::Binary(5), true),
                sys_col(7, "tds_collation_100", SqlType::Binary(5), true),
                sys_col(8, "collation_28", SqlType::NVarChar(Some(128)), true),
                sys_col(9, "collation_90", SqlType::NVarChar(Some(128)), true),
                sys_col(10, "collation_100", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("SYS", "DM_EXEC_SESSIONS") => Some((
            "__view_sys_dm_exec_sessions",
            vec![
                sys_col(1, "session_id", SqlType::SmallInt, false),
                sys_col(2, "login_name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "host_name", SqlType::NVarChar(Some(128)), true),
                sys_col(4, "program_name", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "status", SqlType::NVarChar(Some(30)), false),
                sys_col(6, "collation_name", SqlType::NVarChar(Some(128)), true),
                sys_col(7, "language", SqlType::NVarChar(Some(128)), true),
                sys_col(8, "client_version", SqlType::Int, true),
                sys_col(9, "client_interface_name", SqlType::NVarChar(Some(32)), true),
                sys_col(10, "date_format", SqlType::NVarChar(Some(3)), true),
                sys_col(11, "date_first", SqlType::SmallInt, false),
                sys_col(12, "text_size", SqlType::Int, false),
                sys_col(13, "quoted_identifier", SqlType::Bit, false),
                sys_col(14, "arithabort", SqlType::Bit, false),
                sys_col(15, "ansi_null_dflt_on", SqlType::Bit, false),
                sys_col(16, "ansi_defaults", SqlType::Bit, false),
                sys_col(17, "ansi_warnings", SqlType::Bit, false),
                sys_col(18, "ansi_padding", SqlType::Bit, false),
                sys_col(19, "ansi_nulls", SqlType::Bit, false),
                sys_col(20, "concat_null_yields_null", SqlType::Bit, false),
                sys_col(21, "transaction_isolation_level", SqlType::SmallInt, false),
                sys_col(22, "lock_timeout", SqlType::Int, false),
                sys_col(23, "deadlock_priority", SqlType::Int, false),
                sys_col(24, "row_count", SqlType::BigInt, false),
                sys_col(25, "prev_error", SqlType::Int, false),
                sys_col(26, "original_login_name", SqlType::NVarChar(Some(128)), false),
                sys_col(27, "nt_domain", SqlType::NVarChar(Some(128)), true),
                sys_col(28, "nt_user_name", SqlType::NVarChar(Some(128)), true),
                sys_col(29, "login_time", SqlType::DateTime, false),
                sys_col(30, "host_process_id", SqlType::Int, true),
                sys_col(31, "database_id", SqlType::SmallInt, false),
                sys_col(32, "is_user_process", SqlType::Bit, false),
            ],
        )),
        ("SYS", "SYSDATABASES") | ("DBO", "SYSDATABASES") => Some((
            "__view_sys_sysdatabases",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "dbid", SqlType::SmallInt, true),
                sys_col(3, "sid", SqlType::VarBinary(Some(85)), true),
                sys_col(4, "mode", SqlType::SmallInt, true),
                sys_col(5, "status", SqlType::Int, true),
                sys_col(6, "status2", SqlType::Int, true),
                sys_col(7, "crdate", SqlType::DateTime, false),
                sys_col(8, "reserved", SqlType::DateTime, false),
                sys_col(9, "category", SqlType::Int, true),
                sys_col(10, "cmptlevel", SqlType::TinyInt, false),
                sys_col(11, "filename", SqlType::NVarChar(Some(260)), true),
                sys_col(12, "version", SqlType::SmallInt, true),
            ],
        )),
        ("SYS", "DM_EXEC_CONNECTIONS") => Some((
            "__view_sys_dm_exec_connections",
            vec![
                sys_col(1, "session_id", SqlType::Int, true),
                sys_col(2, "connection_id", SqlType::Int, true),
                sys_col(3, "net_transport", SqlType::NVarChar(Some(40)), false),
                sys_col(4, "protocol_type", SqlType::NVarChar(Some(40)), true),
                sys_col(5, "protocol_version", SqlType::Int, true),
                sys_col(6, "endpoint_id", SqlType::Int, true),
                sys_col(7, "encrypt_option", SqlType::NVarChar(Some(40)), false),
                sys_col(8, "auth_scheme", SqlType::NVarChar(Some(40)), false),
                sys_col(9, "node_affinity", SqlType::SmallInt, false),
                sys_col(10, "num_reads", SqlType::Int, true),
                sys_col(11, "num_writes", SqlType::Int, true),
                sys_col(12, "connect_time", SqlType::DateTime, false),
                sys_col(13, "client_net_address", SqlType::VarChar(Some(48)), true),
                sys_col(14, "client_tcp_port", SqlType::Int, true),
                sys_col(15, "local_net_address", SqlType::VarChar(Some(48)), true),
                sys_col(16, "local_tcp_port", SqlType::Int, true),
                sys_col(17, "most_recent_sql_handle", SqlType::VarBinary(Some(64)), true),
            ],
        )),
        ("SYS", "DM_EXEC_REQUESTS") => Some((
            "__view_sys_dm_exec_requests",
            vec![
                sys_col(1, "session_id", SqlType::SmallInt, false),
                sys_col(2, "request_id", SqlType::Int, false),
                sys_col(3, "status", SqlType::NVarChar(Some(30)), false),
                sys_col(4, "command", SqlType::NVarChar(Some(32)), false),
                sys_col(5, "blocking_session_id", SqlType::SmallInt, false),
            ],
        )),
        ("SYS", "DM_DB_INDEX_USAGE_STATS") => Some((
            "__view_sys_dm_db_index_usage_stats",
            vec![
                sys_col(1, "database_id", SqlType::SmallInt, false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "index_id", SqlType::Int, false),
                sys_col(4, "user_seeks", SqlType::BigInt, false),
                sys_col(5, "user_scans", SqlType::BigInt, false),
                sys_col(6, "user_lookups", SqlType::BigInt, false),
                sys_col(7, "user_updates", SqlType::BigInt, false),
            ],
        )),
        ("SYS", "FULLTEXT_CATALOGS") => Some((
            "__view_sys_fulltext_catalogs",
            vec![
                sys_col(1, "fulltext_catalog_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "is_default", SqlType::Bit, false),
            ],
        )),
        ("SYS", "FULLTEXT_INDEXES") => Some((
            "__view_sys_fulltext_indexes",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "unique_index_id", SqlType::Int, false),
                sys_col(3, "fulltext_catalog_id", SqlType::Int, false),
                sys_col(4, "is_enabled", SqlType::Bit, false),
            ],
        )),
        ("SYS", "SERVICE_MESSAGE_TYPES") => Some((
            "__view_sys_service_message_types",
            vec![
                sys_col(1, "message_type_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "validation", SqlType::Char(2), false),
            ],
        )),
        ("SYS", "SERVICE_CONTRACTS") => Some((
            "__view_sys_service_contracts",
            vec![
                sys_col(1, "service_contract_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("SYS", "SERVICE_QUEUES") => Some((
            "__view_sys_service_queues",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "type", SqlType::Char(2), false),
                sys_col(6, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "is_receive_enabled", SqlType::Bit, false),
                sys_col(8, "is_enqueue_enabled", SqlType::Bit, false),
            ],
        )),
        ("SYS", "SERVICES") => Some((
            "__view_sys_services",
            vec![
                sys_col(1, "service_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "service_queue_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "TIME_ZONE_INFO") => Some((
            "__view_sys_time_zone_info",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "current_utc_offset", SqlType::NVarChar(Some(6)), false),
                sys_col(3, "is_currently_dst", SqlType::Bit, false),
            ],
        )),
        ("SYS", "DATABASE_ROLE_MEMBERS") => Some((
            "__view_sys_database_role_members",
            vec![
                sys_col(1, "role_principal_id", SqlType::Int, false),
                sys_col(2, "member_principal_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "DATABASE_PERMISSIONS") => Some((
            "__view_sys_database_permissions",
            vec![
                sys_col(1, "class_desc", SqlType::NVarChar(Some(60)), false),
                sys_col(2, "major_id", SqlType::Int, false),
                sys_col(3, "grantee_principal_id", SqlType::Int, false),
                sys_col(4, "permission_name", SqlType::NVarChar(Some(128)), false),
                sys_col(5, "state", SqlType::Char(1), false),
            ],
        )),
        ("SYS", "SECURITY_POLICIES") => Some((
            "__view_sys_security_policies",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "is_enabled", SqlType::Bit, false),
            ],
        )),
        ("SYS", "SECURITY_PREDICATES") => Some((
            "__view_sys_security_predicates",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "security_predicate_id", SqlType::Int, false),
                sys_col(3, "target_object_id", SqlType::Int, false),
                sys_col(4, "predicate_definition", SqlType::NVarChar(None), true),
                sys_col(5, "predicate_type", SqlType::Int, false),
                sys_col(6, "predicate_type_desc", SqlType::NVarChar(Some(60)), true),
            ],
        )),
        ("SYS", "MASKED_COLUMNS") => Some((
            "__view_sys_masked_columns",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "column_id", SqlType::Int, false),
                sys_col(3, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "is_masked", SqlType::Bit, false),
                sys_col(5, "masking_function", SqlType::NVarChar(Some(4000)), true),
            ],
        )),
        ("SYS", "CONFIGURATIONS") => Some((
            "__view_sys_configurations",
            vec![
                sys_col(1, "configuration_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "value", SqlType::SqlVariant, true),
                sys_col(4, "minimum", SqlType::SqlVariant, true),
                sys_col(5, "maximum", SqlType::SqlVariant, true),
                sys_col(6, "value_in_use", SqlType::SqlVariant, true),
                sys_col(7, "description", SqlType::NVarChar(Some(255)), false),
                sys_col(8, "is_dynamic", SqlType::Bit, false),
                sys_col(9, "is_advanced", SqlType::Bit, false),
            ],
        )),
        ("SYS", "FILEGROUPS") => Some((
            "__view_sys_filegroups",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "data_space_id", SqlType::Int, false),
                sys_col(3, "type", SqlType::Char(2), false),
                sys_col(4, "type_desc", SqlType::NVarChar(Some(60)), false),
                sys_col(5, "is_default", SqlType::Bit, false),
            ],
        )),
        ("INFORMATION_SCHEMA", "VIEWS") => Some((
            "__view_info_views",
            vec![
                sys_col(1, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "VIEW_DEFINITION", SqlType::NVarChar(None), true),
                sys_col(5, "CHECK_OPTION", SqlType::VarChar(Some(7)), true),
                sys_col(6, "IS_UPDATABLE", SqlType::VarChar(Some(2)), false),
            ],
        )),
        ("INFORMATION_SCHEMA", "REFERENTIAL_CONSTRAINTS") => Some((
            "__view_info_referential_constraints",
            vec![
                sys_col(1, "CONSTRAINT_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "CONSTRAINT_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "CONSTRAINT_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "UNIQUE_CONSTRAINT_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "UNIQUE_CONSTRAINT_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "UNIQUE_CONSTRAINT_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(7, "MATCH_OPTION", SqlType::VarChar(Some(7)), true),
                sys_col(8, "UPDATE_RULE", SqlType::VarChar(Some(11)), true),
                sys_col(9, "DELETE_RULE", SqlType::VarChar(Some(11)), true),
            ],
        )),
        ("INFORMATION_SCHEMA", "CHECK_CONSTRAINTS") => Some((
            "__view_info_check_constraints",
            vec![
                sys_col(1, "CONSTRAINT_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "CONSTRAINT_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "CONSTRAINT_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "CHECK_CLAUSE", SqlType::NVarChar(None), true),
            ],
        )),
        ("INFORMATION_SCHEMA", "PARAMETERS") => Some((
            "__view_info_parameters",
            vec![
                sys_col(1, "SPECIFIC_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "SPECIFIC_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "SPECIFIC_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "ORDINAL_POSITION", SqlType::Int, false),
                sys_col(5, "PARAMETER_MODE", SqlType::NVarChar(Some(10)), true),
                sys_col(6, "IS_RESULT", SqlType::NVarChar(Some(3)), true),
                sys_col(7, "PARAMETER_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(8, "DATA_TYPE", SqlType::NVarChar(Some(128)), true),
                sys_col(9, "CHARACTER_MAXIMUM_LENGTH", SqlType::Int, true),
                sys_col(10, "NUMERIC_PRECISION", SqlType::TinyInt, true),
                sys_col(11, "NUMERIC_SCALE", SqlType::Int, true),
            ],
        )),
        ("INFORMATION_SCHEMA", "DOMAINS") => Some((
            "__view_info_domains",
            vec![
                sys_col(1, "DOMAIN_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "DOMAIN_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "DOMAIN_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "DATA_TYPE", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "CHARACTER_MAXIMUM_LENGTH", SqlType::Int, true),
                sys_col(6, "CHARACTER_OCTET_LENGTH", SqlType::Int, true),
                sys_col(7, "COLLATION_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(8, "COLLATION_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(9, "COLLATION_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(10, "CHARACTER_SET_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(11, "CHARACTER_SET_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(12, "CHARACTER_SET_NAME", SqlType::NVarChar(Some(128)), true),
                sys_col(13, "NUMERIC_PRECISION", SqlType::TinyInt, true),
                sys_col(14, "NUMERIC_PRECISION_RADIX", SqlType::SmallInt, true),
                sys_col(15, "NUMERIC_SCALE", SqlType::Int, true),
                sys_col(16, "DATETIME_PRECISION", SqlType::SmallInt, true),
                sys_col(17, "DOMAIN_DEFAULT", SqlType::NVarChar(Some(4000)), true),
            ],
        )),
        ("SYS", "CHANGE_TRACKING_DATABASES") => Some((
            "__view_sys_change_tracking_databases",
            vec![
                sys_col(1, "database_id", SqlType::Int, false),
                sys_col(2, "is_auto_cleanup_on", SqlType::Bit, false),
                sys_col(3, "retention_period", SqlType::Int, false),
                sys_col(4, "retention_period_units", SqlType::TinyInt, false),
                sys_col(5, "retention_period_units_desc", SqlType::NVarChar(Some(60)), false),
                sys_col(6, "max_cleanup_version", SqlType::BigInt, false),
            ],
        )),
        ("SYS", "CHANGE_TRACKING_TABLES") => Some((
            "__view_sys_change_tracking_tables",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "is_track_columns_updated_on", SqlType::Bit, false),
                sys_col(3, "min_valid_version", SqlType::BigInt, false),
                sys_col(4, "begin_version", SqlType::BigInt, false),
                sys_col(5, "cleanup_version", SqlType::BigInt, false),
            ],
        )),
        ("CDC", "CHANGE_TABLES") => Some((
            "__view_cdc_change_tables",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "source_object_id", SqlType::Int, false),
                sys_col(3, "capture_instance", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "create_date", SqlType::DateTime, false),
                sys_col(5, "supports_net_changes", SqlType::Bit, false),
                sys_col(6, "role_name", SqlType::NVarChar(Some(128)), true),
                sys_col(7, "start_lsn", SqlType::Binary(10), false),
            ],
        )),
        ("SYS", "DM_DATABASE_ENCRYPTION_KEYS") => Some((
            "__view_sys_dm_database_encryption_keys",
            vec![
                sys_col(1, "database_id", SqlType::Int, false),
                sys_col(2, "database_name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "encryption_state", SqlType::Int, false),
                sys_col(4, "key_algorithm", SqlType::NVarChar(Some(128)), false),
                sys_col(5, "key_length", SqlType::Int, false),
                sys_col(6, "encryptor_name", SqlType::NVarChar(Some(128)), false),
                sys_col(7, "create_date", SqlType::DateTime, false),
            ],
        )),
        ("SYS", "CERTIFICATES") => Some((
            "__view_sys_certificates",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "certificate_id", SqlType::Int, false),
                sys_col(3, "principal_id", SqlType::Int, true),
                sys_col(4, "pvt_key_encryption_type", SqlType::Char(2), false),
                sys_col(5, "pvt_key_encryption_type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(6, "is_active_for_begin_dialog", SqlType::Bit, true),
                sys_col(7, "issuer_name", SqlType::NVarChar(Some(4000)), true),
                sys_col(8, "cert_serial_number", SqlType::NVarChar(Some(64)), true),
                sys_col(9, "sid", SqlType::VarBinary(Some(85)), true),
                sys_col(10, "string_sid", SqlType::NVarChar(Some(128)), true),
                sys_col(11, "subject", SqlType::NVarChar(Some(4000)), false),
                sys_col(12, "expiry_date", SqlType::DateTime, false),
                sys_col(13, "start_date", SqlType::DateTime, false),
                sys_col(14, "thumbprint", SqlType::VarBinary(Some(32)), false),
                sys_col(15, "attested_by", SqlType::NVarChar(Some(260)), true),
                sys_col(16, "pvt_key_last_backup_date", SqlType::DateTime, true),
                sys_col(17, "key_length", SqlType::Int, true),
            ],
        )),
        ("SYS", "ASSEMBLIES") => Some((
            "__view_sys_assemblies",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "principal_id", SqlType::Int, true),
                sys_col(3, "assembly_id", SqlType::Int, false),
                sys_col(4, "clr_name", SqlType::NVarChar(Some(4000)), true),
                sys_col(5, "permission_set", SqlType::TinyInt, true),
                sys_col(6, "permission_set_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "is_visible", SqlType::Bit, false),
                sys_col(8, "create_date", SqlType::DateTime, false),
                sys_col(9, "modify_date", SqlType::DateTime, false),
                sys_col(10, "is_user_defined", SqlType::Bit, true),
            ],
        )),
        ("SYS", "SYMMETRIC_KEYS") => Some((
            "__view_sys_symmetric_keys",
            vec![
                sys_col(1, "symmetric_key_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "key_length", SqlType::Int, false),
                sys_col(4, "key_algorithm", SqlType::Char(16), false),
                sys_col(5, "create_date", SqlType::DateTime, false),
                sys_col(6, "key_guid", SqlType::UniqueIdentifier, false),
                sys_col(7, "algorithm_desc", SqlType::NVarChar(Some(60)), false),
            ],
        )),
        ("SYS", "COLUMN_MASTER_KEYS") => Some((
            "__view_sys_column_master_keys",
            vec![
                sys_col(1, "column_master_key_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "key_store_provider_name", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "key_path", SqlType::NVarChar(Some(4000)), false),
                sys_col(5, "create_date", SqlType::DateTime, false),
            ],
        )),
        ("SYS", "COLUMN_ENCRYPTION_KEYS") => Some((
            "__view_sys_column_encryption_keys",
            vec![
                sys_col(1, "column_encryption_key_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "create_date", SqlType::DateTime, false),
            ],
        )),
        ("SYS", "COLUMN_ENCRYPTION_KEY_VALUES") => Some((
            "__view_sys_column_encryption_key_values",
            vec![
                sys_col(1, "column_encryption_key_id", SqlType::Int, false),
                sys_col(2, "column_master_key_id", SqlType::Int, false),
                sys_col(3, "encrypted_value", SqlType::VarBinary(Some(8000)), false),
                sys_col(4, "encryption_algorithm_name", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("SYS", "QUERY_STORE_QUERY_TEXT") => Some((
            "__view_sys_query_store_query_text",
            vec![
                sys_col(1, "query_text_id", SqlType::BigInt, false),
                sys_col(2, "query_sql_text", SqlType::NVarChar(None), false),
            ],
        )),
        ("SYS", "QUERY_STORE_QUERY") => Some((
            "__view_sys_query_store_query",
            vec![
                sys_col(1, "query_id", SqlType::BigInt, false),
                sys_col(2, "query_text_id", SqlType::BigInt, false),
                sys_col(3, "object_id", SqlType::Int, false),
                sys_col(4, "count_compiles", SqlType::BigInt, false),
                sys_col(5, "last_execution_time", SqlType::DateTime2(7), false),
            ],
        )),
        ("SYS", "QUERY_STORE_PLAN") => Some((
            "__view_sys_query_store_plan",
            vec![
                sys_col(1, "plan_id", SqlType::BigInt, false),
                sys_col(2, "query_id", SqlType::BigInt, false),
                sys_col(3, "query_plan", SqlType::NVarChar(None), false),
                sys_col(4, "is_forced_plan", SqlType::Bit, false),
                sys_col(5, "last_execution_time", SqlType::DateTime2(7), false),
            ],
        )),
        ("SYS", "QUERY_STORE_RUNTIME_STATS") => Some((
            "__view_sys_query_store_runtime_stats",
            vec![
                sys_col(1, "runtime_stats_id", SqlType::BigInt, false),
                sys_col(2, "plan_id", SqlType::BigInt, false),
                sys_col(3, "count_executions", SqlType::BigInt, false),
                sys_col(4, "avg_duration", SqlType::Float, false),
                sys_col(5, "last_duration", SqlType::Float, false),
                sys_col(6, "avg_logical_io_reads", SqlType::Float, false),
                sys_col(7, "last_execution_time", SqlType::DateTime2(7), false),
            ],
        )),
        ("SYS", "SERVERS") => Some((
            "__view_sys_servers",
            vec![
                sys_col(1, "server_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "product", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "provider", SqlType::NVarChar(Some(128)), false),
                sys_col(5, "data_source", SqlType::NVarChar(Some(4000)), true),
                sys_col(6, "catalog", SqlType::NVarChar(Some(128)), true),
                sys_col(7, "is_linked", SqlType::Bit, false),
                sys_col(8, "is_data_access_enabled", SqlType::Bit, false),
            ],
        )),
        ("SYS", "SQL_DEPENDENCIES") => Some((
            "__view_sys_sql_dependencies",
            vec![
                sys_col(1, "class", SqlType::TinyInt, false),
                sys_col(2, "class_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(3, "object_id", SqlType::Int, false),
                sys_col(4, "column_id", SqlType::Int, false),
                sys_col(5, "referenced_major_id", SqlType::Int, false),
                sys_col(6, "referenced_minor_id", SqlType::Int, false),
                sys_col(7, "is_selected", SqlType::Bit, false),
                sys_col(8, "is_updated", SqlType::Bit, false),
                sys_col(9, "is_select_all", SqlType::Bit, false),
            ],
        )),
        ("SYS", "SQL_EXPRESSION_DEPENDENCIES") => Some((
            "__view_sys_sql_expression_dependencies",
            vec![
                sys_col(1, "referencing_id", SqlType::Int, false),
                sys_col(2, "referencing_minor_id", SqlType::Int, false),
                sys_col(3, "referencing_class", SqlType::TinyInt, false),
                sys_col(4, "referencing_class_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(5, "is_schema_bound_reference", SqlType::Bit, false),
                sys_col(6, "referenced_class", SqlType::TinyInt, true),
                sys_col(7, "referenced_class_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(8, "referenced_server_name", SqlType::NVarChar(Some(128)), true),
                sys_col(9, "referenced_database_name", SqlType::NVarChar(Some(128)), true),
                sys_col(10, "referenced_schema_name", SqlType::NVarChar(Some(128)), true),
                sys_col(11, "referenced_entity_name", SqlType::NVarChar(Some(128)), false),
                sys_col(12, "referenced_id", SqlType::Int, true),
                sys_col(13, "referenced_minor_id", SqlType::Int, true),
                sys_col(14, "is_caller_dependent", SqlType::Bit, false),
                sys_col(15, "is_ambiguous", SqlType::Bit, false),
            ],
        )),
        ("SYS", "DATA_SPACES") => Some((
            "__view_sys_data_spaces",
            vec![
                sys_col(1, "data_space_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "type", SqlType::Char(2), false),
                sys_col(4, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(5, "is_default", SqlType::Bit, false),
                sys_col(6, "is_system", SqlType::Bit, false),
            ],
        )),
        ("SYS", "MESSAGES") => Some((
            "__view_sys_messages",
            vec![
                sys_col(1, "message_id", SqlType::Int, false),
                sys_col(2, "language_id", SqlType::SmallInt, false),
                sys_col(3, "severity", SqlType::TinyInt, true),
                sys_col(4, "is_event_logged", SqlType::Bit, false),
                sys_col(5, "text", SqlType::NVarChar(Some(2048)), false),
            ],
        )),
        ("SYS", "SYSMESSAGES") => Some((
            "__view_sys_sysmessages",
            vec![
                sys_col(1, "error", SqlType::Int, false),
                sys_col(2, "severity", SqlType::TinyInt, true),
                sys_col(3, "dlevel", SqlType::SmallInt, true),
                sys_col(4, "description", SqlType::NVarChar(Some(255)), true),
                sys_col(5, "msglangid", SqlType::SmallInt, false),
            ],
        )),
        ("SYS", "SYSCONFIGURES") | ("SYS", "SYSCURCONFIGS") => Some((
            "__view_sys_sysconfigures",
            vec![
                sys_col(1, "config", SqlType::SmallInt, false),
                sys_col(2, "value", SqlType::Int, false),
                sys_col(3, "comment", SqlType::NVarChar(Some(255)), false),
                sys_col(4, "status", SqlType::SmallInt, false),
            ],
        )),
        ("SYS", "SYSUSERS") => Some((
            "__view_sys_sysusers",
            vec![
                sys_col(1, "uid", SqlType::SmallInt, false),
                sys_col(2, "status", SqlType::SmallInt, true),
                sys_col(3, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "sid", SqlType::VarBinary(Some(85)), true),
                sys_col(5, "roles", SqlType::VarBinary(Some(2048)), true),
                sys_col(6, "createdate", SqlType::DateTime, false),
                sys_col(7, "updatedate", SqlType::DateTime, false),
                sys_col(8, "islogin", SqlType::Int, true),
                sys_col(9, "issqlrole", SqlType::Int, true),
                sys_col(10, "issqluser", SqlType::Int, true),
            ],
        )),
        ("SYS", "SYSLOGINS") => Some((
            "__view_sys_syslogins",
            vec![
                sys_col(1, "sid", SqlType::VarBinary(Some(85)), true),
                sys_col(2, "status", SqlType::SmallInt, true),
                sys_col(3, "createdate", SqlType::DateTime, false),
                sys_col(4, "updatedate", SqlType::DateTime, false),
                sys_col(5, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(6, "dbname", SqlType::NVarChar(Some(128)), true),
                sys_col(7, "language", SqlType::NVarChar(Some(128)), true),
                sys_col(8, "sysadmin", SqlType::Int, true),
                sys_col(9, "securityadmin", SqlType::Int, true),
                sys_col(10, "serveradmin", SqlType::Int, true),
                sys_col(11, "setupadmin", SqlType::Int, true),
                sys_col(12, "processadmin", SqlType::Int, true),
                sys_col(13, "diskadmin", SqlType::Int, true),
                sys_col(14, "dbcreator", SqlType::Int, true),
                sys_col(15, "bulkadmin", SqlType::Int, true),
                sys_col(16, "loginname", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("SYS", "SYSMEMBERS") => Some((
            "__view_sys_sysmembers",
            vec![
                sys_col(1, "groupuid", SqlType::SmallInt, false),
                sys_col(2, "memberuid", SqlType::SmallInt, false),
            ],
        )),
        ("SYS", "SERVER_PERMISSIONS") => Some((
            "__view_sys_server_permissions",
            vec![
                sys_col(1, "class_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(2, "major_id", SqlType::Int, false),
                sys_col(3, "minor_id", SqlType::Int, false),
                sys_col(4, "grantee_principal_id", SqlType::Int, false),
                sys_col(5, "grantor_principal_id", SqlType::Int, false),
                sys_col(6, "type", SqlType::Char(4), false),
                sys_col(7, "permission_name", SqlType::NVarChar(Some(128)), true),
                sys_col(8, "state", SqlType::Char(1), false),
                sys_col(9, "state_desc", SqlType::NVarChar(Some(60)), true),
            ],
        )),
        ("SYS", "SERVER_ROLE_MEMBERS") => Some((
            "__view_sys_server_role_members",
            vec![
                sys_col(1, "role_principal_id", SqlType::Int, false),
                sys_col(2, "member_principal_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "STATS_COLUMNS") => Some((
            "__view_sys_stats_columns",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "stats_id", SqlType::Int, false),
                sys_col(3, "stats_column_id", SqlType::Int, false),
                sys_col(4, "column_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "ALL_PARAMETERS") => Some((
            "__view_sys_all_parameters",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "parameter_id", SqlType::Int, false),
                sys_col(4, "system_type_id", SqlType::TinyInt, false),
                sys_col(5, "user_type_id", SqlType::Int, false),
                sys_col(6, "max_length", SqlType::SmallInt, false),
                sys_col(7, "precision", SqlType::TinyInt, false),
                sys_col(8, "scale", SqlType::TinyInt, false),
                sys_col(9, "is_output", SqlType::Bit, false),
                sys_col(10, "is_cursor_ref", SqlType::Bit, false),
                sys_col(11, "has_default_value", SqlType::Bit, false),
                sys_col(12, "is_xml_document", SqlType::Bit, false),
                sys_col(13, "default_value", SqlType::SqlVariant, true),
                sys_col(14, "xml_collection_id", SqlType::Int, false),
                sys_col(15, "is_readonly", SqlType::Bit, false),
                sys_col(16, "is_nullable", SqlType::Bit, true),
                sys_col(17, "encryption_type", SqlType::Int, true),
                sys_col(18, "encryption_type_desc", SqlType::NVarChar(Some(64)), true),
                sys_col(19, "encryption_algorithm_name", SqlType::NVarChar(Some(128)), true),
                sys_col(20, "column_encryption_key_id", SqlType::Int, true),
                sys_col(21, "column_encryption_key_database_name", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("SYS", "SYSTEM_VIEWS") => Some((
            "__view_sys_system_views",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "schema_id", SqlType::Int, false),
                sys_col(4, "parent_object_id", SqlType::Int, false),
                sys_col(5, "type", SqlType::Char(2), false),
                sys_col(6, "type_desc", SqlType::NVarChar(Some(60)), true),
            ],
        )),
        ("SYS", "SYSTEM_SQL_MODULES") => Some((
            "__view_sys_system_sql_modules",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "definition", SqlType::NVarChar(None), true),
                sys_col(3, "uses_ansi_nulls", SqlType::Bit, true),
                sys_col(4, "uses_quoted_identifier", SqlType::Bit, true),
                sys_col(5, "is_schema_bound", SqlType::Bit, true),
                sys_col(6, "uses_database_collation", SqlType::Bit, true),
                sys_col(7, "is_recompiled", SqlType::Bit, true),
                sys_col(8, "null_on_null_input", SqlType::Bit, true),
                sys_col(9, "execute_as_principal_id", SqlType::Int, true),
                sys_col(10, "uses_native_compilation", SqlType::Bit, true),
            ],
        )),
        ("SYS", "XML_SCHEMA_COLLECTIONS") => Some((
            "__view_sys_xml_schema_collections",
            vec![
                sys_col(1, "xml_collection_id", SqlType::Int, false),
                sys_col(2, "schema_id", SqlType::Int, false),
                sys_col(3, "principal_id", SqlType::Int, true),
                sys_col(4, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(5, "create_date", SqlType::DateTime, false),
                sys_col(6, "modify_date", SqlType::DateTime, false),
            ],
        )),
        ("SYS", "DM_TRAN_LOCKS") => Some((
            "__view_sys_dm_tran_locks",
            vec![
                sys_col(1, "resource_type", SqlType::NVarChar(Some(60)), false),
                sys_col(2, "resource_database_id", SqlType::Int, false),
                sys_col(3, "resource_associated_entity_id", SqlType::BigInt, false),
                sys_col(4, "resource_description", SqlType::NVarChar(Some(256)), false),
                sys_col(5, "request_mode", SqlType::NVarChar(Some(60)), false),
                sys_col(6, "request_type", SqlType::NVarChar(Some(60)), false),
                sys_col(7, "request_status", SqlType::NVarChar(Some(60)), false),
                sys_col(8, "request_session_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "DM_OS_SYS_INFO") => Some((
            "__view_sys_dm_os_sys_info",
            vec![
                sys_col(1, "cpu_count", SqlType::Int, false),
                sys_col(2, "hyperthread_ratio", SqlType::Int, false),
                sys_col(3, "physical_memory_kb", SqlType::BigInt, false),
                sys_col(4, "virtual_memory_kb", SqlType::BigInt, false),
                sys_col(5, "max_workers_count", SqlType::Int, false),
                sys_col(6, "scheduler_count", SqlType::Int, false),
            ],
        )),
        ("SYS", "DM_OS_HOST_INFO") => Some((
            "__view_sys_dm_os_host_info",
            vec![
                sys_col(1, "host_platform", SqlType::NVarChar(Some(256)), false),
                sys_col(2, "host_distribution", SqlType::NVarChar(Some(256)), false),
                sys_col(3, "host_release", SqlType::NVarChar(Some(256)), false),
                sys_col(4, "host_service_pack_level", SqlType::NVarChar(Some(256)), false),
                sys_col(5, "host_sku", SqlType::Int, true),
                sys_col(6, "os_language_version", SqlType::Int, false),
            ],
        )),
        ("SYS", "DM_DB_PARTITION_STATS") => Some((
            "__view_sys_dm_db_partition_stats",
            vec![
                sys_col(1, "partition_id", SqlType::BigInt, true),
                sys_col(2, "object_id", SqlType::Int, false),
                sys_col(3, "index_id", SqlType::Int, false),
                sys_col(4, "partition_number", SqlType::Int, false),
                sys_col(5, "row_count", SqlType::BigInt, false),
                sys_col(6, "in_row_data_page_count", SqlType::BigInt, false),
                sys_col(7, "used_page_count", SqlType::BigInt, false),
                sys_col(8, "reserved_page_count", SqlType::BigInt, false),
            ],
        )),
        ("SYS", "DM_HADR_DATABASE_REPLICA_STATES") => Some((
            "__view_sys_dm_hadr_database_replica_states",
            vec![
                sys_col(1, "database_id", SqlType::Int, false),
                sys_col(2, "is_local", SqlType::Bit, false),
                sys_col(3, "synchronization_state", SqlType::TinyInt, false),
                sys_col(4, "synchronization_state_desc", SqlType::NVarChar(Some(60)), false),
                sys_col(5, "synchronization_health", SqlType::TinyInt, false),
                sys_col(6, "synchronization_health_desc", SqlType::NVarChar(Some(60)), false),
                sys_col(7, "is_primary_replica", SqlType::Bit, false),
            ],
        )),
        ("INFORMATION_SCHEMA", "TABLE_PRIVILEGES") => Some((
            "__view_info_table_privileges",
            vec![
                sys_col(1, "GRANTOR", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "GRANTEE", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(4, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(6, "PRIVILEGE_TYPE", SqlType::VarChar(Some(10)), true),
                sys_col(7, "IS_GRANTABLE", SqlType::VarChar(Some(3)), true),
            ],
        )),
        ("INFORMATION_SCHEMA", "COLUMN_PRIVILEGES") => Some((
            "__view_info_column_privileges",
            vec![
                sys_col(1, "GRANTOR", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "GRANTEE", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(4, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(6, "COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(7, "PRIVILEGE_TYPE", SqlType::VarChar(Some(10)), true),
                sys_col(8, "IS_GRANTABLE", SqlType::VarChar(Some(3)), true),
            ],
        )),
        ("INFORMATION_SCHEMA", "ROUTINE_COLUMNS") => Some((
            "__view_info_routine_columns",
            vec![
                sys_col(1, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(5, "ORDINAL_POSITION", SqlType::Int, false),
                sys_col(6, "DATA_TYPE", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("INFORMATION_SCHEMA", "VIEW_TABLE_USAGE") => Some((
            "__view_info_view_table_usage",
            vec![
                sys_col(1, "VIEW_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "VIEW_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "VIEW_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("INFORMATION_SCHEMA", "VIEW_COLUMN_USAGE") => Some((
            "__view_info_view_column_usage",
            vec![
                sys_col(1, "VIEW_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "VIEW_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "VIEW_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(7, "COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("INFORMATION_SCHEMA", "CONSTRAINT_TABLE_USAGE") => Some((
            "__view_info_constraint_table_usage",
            vec![
                sys_col(1, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "CONSTRAINT_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "CONSTRAINT_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "CONSTRAINT_NAME", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("INFORMATION_SCHEMA", "DOMAIN_CONSTRAINTS") => Some((
            "__view_info_domain_constraints",
            vec![
                sys_col(1, "CONSTRAINT_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "CONSTRAINT_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "CONSTRAINT_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "DOMAIN_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "DOMAIN_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "DOMAIN_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(7, "IS_DEFERRABLE", SqlType::VarChar(Some(2)), false),
                sys_col(8, "INITIALLY_DEFERRED", SqlType::VarChar(Some(2)), false),
            ],
        )),
        ("INFORMATION_SCHEMA", "SEQUENCES") => Some((
            "__view_info_sequences",
            vec![
                sys_col(1, "SEQUENCE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "SEQUENCE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "SEQUENCE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "DATA_TYPE", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "NUMERIC_PRECISION", SqlType::SmallInt, true),
                sys_col(6, "NUMERIC_PRECISION_RADIX", SqlType::SmallInt, true),
                sys_col(7, "NUMERIC_SCALE", SqlType::Int, true),
                sys_col(8, "START_VALUE", SqlType::NVarChar(Some(128)), true),
                sys_col(9, "MINIMUM_VALUE", SqlType::NVarChar(Some(128)), true),
                sys_col(10, "MAXIMUM_VALUE", SqlType::NVarChar(Some(128)), true),
                sys_col(11, "INCREMENT", SqlType::NVarChar(Some(128)), true),
                sys_col(12, "CYCLE_OPTION", SqlType::Int, false),
            ],
        )),
        ("INFORMATION_SCHEMA", "COLUMN_DOMAIN_USAGE") => Some((
            "__view_info_column_domain_usage",
            vec![
                sys_col(1, "DOMAIN_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(2, "DOMAIN_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "DOMAIN_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                sys_col(7, "COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("SYS", "ASYMMETRIC_KEYS") => Some((
            "__view_sys_asymmetric_keys",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "principal_id", SqlType::Int, false),
                sys_col(3, "asymmetric_key_id", SqlType::Int, false),
                sys_col(4, "pvt_key_encryption_type", SqlType::Char(2), false),
                sys_col(5, "pvt_key_encryption_type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(6, "thumbprint", SqlType::VarBinary(Some(32)), false),
                sys_col(7, "algorithm", SqlType::Char(2), false),
                sys_col(8, "algorithm_desc", SqlType::NVarChar(Some(60)), false),
                sys_col(9, "key_length", SqlType::Int, false),
                sys_col(10, "public_key", SqlType::VarBinary(Some(8000)), false),
                sys_col(11, "create_date", SqlType::DateTime, false),
            ],
        )),
        ("SYS", "CREDENTIALS") => Some((
            "__view_sys_credentials",
            vec![
                sys_col(1, "credential_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "credential_identity", SqlType::NVarChar(Some(4000)), true),
                sys_col(4, "create_date", SqlType::DateTime, true),
                sys_col(5, "modify_date", SqlType::DateTime, true),
                sys_col(6, "target_type", SqlType::NVarChar(Some(100)), true),
                sys_col(7, "target_id", SqlType::Int, true),
            ],
        )),
        ("SYS", "ENDPOINTS") => Some((
            "__view_sys_endpoints",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "endpoint_id", SqlType::Int, false),
                sys_col(3, "principal_id", SqlType::Int, false),
                sys_col(4, "protocol", SqlType::TinyInt, false),
                sys_col(5, "protocol_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(6, "type", SqlType::TinyInt, false),
                sys_col(7, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(8, "state", SqlType::TinyInt, false),
                sys_col(9, "state_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(10, "is_admin_endpoint", SqlType::Bit, false),
            ],
        )),
        ("SYS", "EVENTS") => Some((
            "__view_sys_events",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "type", SqlType::Int, false),
                sys_col(3, "type_desc", SqlType::NVarChar(Some(60)), false),
                sys_col(4, "is_trigger_event", SqlType::Bit, false),
                sys_col(5, "event_group_type", SqlType::Int, true),
                sys_col(6, "event_group_type_desc", SqlType::NVarChar(Some(60)), true),
            ],
        )),
        ("SYS", "HASH_INDEXES") => Some((
            "__view_sys_hash_indexes",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "index_id", SqlType::Int, false),
                sys_col(4, "type", SqlType::TinyInt, false),
                sys_col(5, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(6, "is_unique", SqlType::Bit, false),
                sys_col(7, "data_space_id", SqlType::Int, false),
                sys_col(8, "ignore_dup_key", SqlType::Bit, false),
                sys_col(9, "is_primary_key", SqlType::Bit, false),
                sys_col(10, "is_unique_constraint", SqlType::Bit, false),
                sys_col(11, "fill_factor", SqlType::TinyInt, false),
                sys_col(12, "is_padded", SqlType::Bit, false),
                sys_col(13, "is_disabled", SqlType::Bit, false),
                sys_col(14, "bucket_count", SqlType::Int, false),
            ],
        )),
        ("SYS", "LINKED_LOGINS") => Some((
            "__view_sys_linked_logins",
            vec![
                sys_col(1, "server_id", SqlType::Int, false),
                sys_col(2, "local_principal_id", SqlType::Int, false),
                sys_col(3, "uses_self_credential", SqlType::Bit, false),
                sys_col(4, "remote_name", SqlType::NVarChar(Some(128)), true),
                sys_col(5, "modify_date", SqlType::DateTime, true),
            ],
        )),
        ("SYS", "LOGIN_TOKEN") => Some((
            "__view_sys_login_token",
            vec![
                sys_col(1, "principal_id", SqlType::Int, false),
                sys_col(2, "sid", SqlType::VarBinary(Some(85)), true),
                sys_col(3, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "type", SqlType::NVarChar(Some(128)), false),
                sys_col(5, "usage", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("SYS", "PARTITION_PARAMETERS") => Some((
            "__view_sys_partition_parameters",
            vec![
                sys_col(1, "function_id", SqlType::Int, false),
                sys_col(2, "parameter_id", SqlType::Int, false),
                sys_col(3, "system_type_id", SqlType::TinyInt, false),
                sys_col(4, "user_type_id", SqlType::Int, false),
                sys_col(5, "max_length", SqlType::SmallInt, false),
                sys_col(6, "precision", SqlType::TinyInt, false),
                sys_col(7, "scale", SqlType::TinyInt, false),
                sys_col(8, "collation_name", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("SYS", "PLAN_GUIDES") => Some((
            "__view_sys_plan_guides",
            vec![
                sys_col(1, "plan_guide_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "create_date", SqlType::DateTime, true),
                sys_col(4, "modify_date", SqlType::DateTime, true),
                sys_col(5, "is_disabled", SqlType::Bit, false),
                sys_col(6, "query_text", SqlType::NVarChar(None), true),
                sys_col(7, "scope_type", SqlType::TinyInt, false),
                sys_col(8, "scope_type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(9, "scope_type_id", SqlType::Int, true),
                sys_col(10, "scope_batch", SqlType::NVarChar(None), true),
                sys_col(11, "parameters", SqlType::NVarChar(None), true),
                sys_col(12, "hints", SqlType::NVarChar(None), true),
            ],
        )),
        ("SYS", "SPATIAL_INDEXES") => Some((
            "__view_sys_spatial_indexes",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "index_id", SqlType::Int, false),
                sys_col(4, "type", SqlType::TinyInt, false),
                sys_col(5, "type_desc", SqlType::NVarChar(Some(60)), false),
                sys_col(6, "is_unique", SqlType::Bit, false),
                sys_col(7, "data_space_id", SqlType::Int, false),
                sys_col(8, "spatial_index_type", SqlType::Int, false),
                sys_col(9, "spatial_index_type_desc", SqlType::NVarChar(Some(60)), false),
                sys_col(10, "tessellation_scheme", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("SYS", "SPATIAL_INDEX_TESSELLATIONS") => Some((
            "__view_sys_spatial_index_tessellations",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "index_id", SqlType::Int, false),
                sys_col(3, "tessellation_scheme", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "bounding_box_xmin", SqlType::Float, true),
                sys_col(5, "bounding_box_ymin", SqlType::Float, true),
                sys_col(6, "bounding_box_xmax", SqlType::Float, true),
                sys_col(7, "bounding_box_ymax", SqlType::Float, true),
                sys_col(8, "cells_per_object", SqlType::Int, true),
            ],
        )),
        ("SYS", "XML_INDEXES") => Some((
            "__view_sys_xml_indexes",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "index_id", SqlType::Int, false),
                sys_col(4, "type", SqlType::TinyInt, false),
                sys_col(5, "type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(6, "is_unique", SqlType::Bit, false),
                sys_col(7, "data_space_id", SqlType::Int, false),
                sys_col(8, "is_disabled", SqlType::Bit, false),
                sys_col(9, "secondary_type", SqlType::Char(1), true),
                sys_col(10, "secondary_type_desc", SqlType::NVarChar(Some(60)), true),
            ],
        )),
        ("SYS", "SYSCOLUMNS") | ("DBO", "SYSCOLUMNS") => Some((
            "__view_sys_syscolumns",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "id", SqlType::Int, false),
                sys_col(3, "xtype", SqlType::TinyInt, false),
                sys_col(4, "typestat", SqlType::TinyInt, false),
                sys_col(5, "xusertype", SqlType::SmallInt, true),
                sys_col(6, "length", SqlType::SmallInt, false),
                sys_col(7, "xprec", SqlType::TinyInt, false),
                sys_col(8, "xscale", SqlType::TinyInt, false),
                sys_col(9, "colid", SqlType::SmallInt, false),
                sys_col(10, "xoffset", SqlType::SmallInt, false),
                sys_col(11, "colstat", SqlType::SmallInt, false),
                sys_col(12, "cdefault", SqlType::Int, false),
                sys_col(13, "domain", SqlType::Int, false),
                sys_col(14, "colorder", SqlType::SmallInt, false),
                sys_col(15, "isnullable", SqlType::Int, false),
            ],
        )),
        ("SYS", "SYSFOREIGNKEYS") | ("DBO", "SYSFOREIGNKEYS") => Some((
            "__view_sys_sysforeignkeys",
            vec![
                sys_col(1, "constid", SqlType::Int, false),
                sys_col(2, "fkeyid", SqlType::Int, false),
                sys_col(3, "rkeyid", SqlType::Int, false),
                sys_col(4, "fkey", SqlType::SmallInt, false),
                sys_col(5, "rkey", SqlType::SmallInt, false),
                sys_col(6, "keyno", SqlType::SmallInt, false),
            ],
        )),
        ("SYS", "SYSINDEXES") | ("DBO", "SYSINDEXES") => Some((
            "__view_sys_sysindexes",
            vec![
                sys_col(1, "id", SqlType::Int, false),
                sys_col(2, "status", SqlType::Int, true),
                sys_col(3, "indid", SqlType::SmallInt, false),
                sys_col(4, "minlen", SqlType::SmallInt, false),
                sys_col(5, "keycnt", SqlType::SmallInt, false),
                sys_col(6, "groupid", SqlType::SmallInt, true),
                sys_col(7, "dpages", SqlType::Int, false),
                sys_col(8, "reserved", SqlType::Int, false),
                sys_col(9, "used", SqlType::Int, false),
                sys_col(10, "rowcnt", SqlType::BigInt, false),
                sys_col(11, "rowmodctr", SqlType::Int, false),
                sys_col(12, "name", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("SYS", "SYSTYPES") | ("DBO", "SYSTYPES") => Some((
            "__view_sys_systypes",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "xtype", SqlType::TinyInt, false),
                sys_col(3, "status", SqlType::TinyInt, false),
                sys_col(4, "xusertype", SqlType::SmallInt, true),
                sys_col(5, "length", SqlType::SmallInt, false),
                sys_col(6, "xprec", SqlType::TinyInt, false),
                sys_col(7, "xscale", SqlType::TinyInt, false),
                sys_col(8, "tdefault", SqlType::Int, false),
                sys_col(9, "domain", SqlType::Int, false),
                sys_col(10, "uid", SqlType::SmallInt, true),
                sys_col(11, "usertype", SqlType::SmallInt, true),
                sys_col(12, "allownulls", SqlType::Bit, false),
                sys_col(13, "type", SqlType::TinyInt, false),
            ],
        )),
        ("SYS", "SYSCHARSETS") | ("DBO", "SYSCHARSETS") => Some((
            "__view_sys_syscharsets",
            vec![
                sys_col(1, "type", SqlType::SmallInt, false),
                sys_col(2, "id", SqlType::TinyInt, false),
                sys_col(3, "csid", SqlType::TinyInt, false),
                sys_col(4, "status", SqlType::SmallInt, false),
                sys_col(5, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "description", SqlType::NVarChar(Some(255)), true),
                sys_col(7, "binarydefinition", SqlType::VarBinary(Some(6000)), true),
                sys_col(8, "definition", SqlType::VarBinary(None), true),
            ],
        )),
        ("SYS", "FULLTEXT_INDEX_COLUMNS") => Some((
            "__view_sys_fulltext_index_columns",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "column_id", SqlType::Int, false),
                sys_col(3, "type_column_id", SqlType::Int, true),
                sys_col(4, "language_id", SqlType::Int, false),
                sys_col(5, "statistical_semantics", SqlType::Int, false),
            ],
        )),
        ("SYS", "FULLTEXT_LANGUAGES") => Some((
            "__view_sys_fulltext_languages",
            vec![
                sys_col(1, "lcid", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("SYS", "FULLTEXT_STOPLISTS") => Some((
            "__view_sys_fulltext_stoplists",
            vec![
                sys_col(1, "stoplist_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "create_date", SqlType::DateTime, true),
                sys_col(4, "modify_date", SqlType::DateTime, true),
                sys_col(5, "principal_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "NUMBERED_PROCEDURES") => Some((
            "__view_sys_numbered_procedures",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "procedure_number", SqlType::SmallInt, false),
                sys_col(3, "definition", SqlType::NVarChar(None), true),
            ],
        )),
        ("SYS", "USER_TOKEN") => Some((
            "__view_sys_user_token",
            vec![
                sys_col(1, "principal_id", SqlType::Int, false),
                sys_col(2, "sid", SqlType::VarBinary(Some(85)), true),
                sys_col(3, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "type", SqlType::NVarChar(Some(128)), false),
                sys_col(5, "usage", SqlType::NVarChar(Some(128)), false),
            ],
        )),
        ("SYS", "AVAILABILITY_GROUPS") => Some((
            "__view_sys_availability_groups",
            vec![
                sys_col(1, "group_id", SqlType::UniqueIdentifier, true),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(3, "failure_condition_level", SqlType::Int, false),
                sys_col(4, "health_check_timeout", SqlType::Int, false),
                sys_col(5, "automated_backup_preference", SqlType::TinyInt, false),
                sys_col(6, "automated_backup_preference_desc", SqlType::NVarChar(Some(60)), true),
            ],
        )),
        ("SYS", "AVAILABILITY_REPLICAS") => Some((
            "__view_sys_availability_replicas",
            vec![
                sys_col(1, "replica_id", SqlType::UniqueIdentifier, true),
                sys_col(2, "group_id", SqlType::UniqueIdentifier, true),
                sys_col(3, "replica_metadata_id", SqlType::Int, false),
                sys_col(4, "replica_server_name", SqlType::NVarChar(Some(256)), true),
                sys_col(5, "availability_mode", SqlType::TinyInt, false),
                sys_col(6, "availability_mode_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "failover_mode", SqlType::TinyInt, false),
                sys_col(8, "failover_mode_desc", SqlType::NVarChar(Some(60)), true),
            ],
        )),
        ("SYS", "DATABASE_MIRRORING") => Some((
            "__view_sys_database_mirroring",
            vec![
                sys_col(1, "database_id", SqlType::Int, false),
                sys_col(2, "mirroring_guid", SqlType::UniqueIdentifier, true),
                sys_col(3, "mirroring_state", SqlType::TinyInt, true),
                sys_col(4, "mirroring_state_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(5, "mirroring_role", SqlType::TinyInt, true),
                sys_col(6, "mirroring_role_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(7, "mirroring_role_sequence", SqlType::Int, true),
                sys_col(8, "mirroring_safety_level", SqlType::TinyInt, true),
                sys_col(9, "mirroring_safety_level_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(10, "mirroring_safety_sequence", SqlType::Int, true),
                sys_col(11, "mirroring_partner_name", SqlType::NVarChar(Some(128)), true),
                sys_col(12, "mirroring_partner_instance", SqlType::NVarChar(Some(128)), true),
                sys_col(13, "mirroring_witness_name", SqlType::NVarChar(Some(128)), true),
                sys_col(14, "mirroring_witness_state", SqlType::TinyInt, true),
                sys_col(15, "mirroring_witness_state_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(16, "mirroring_failover_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
                sys_col(17, "mirroring_connection_timeout", SqlType::Int, true),
                sys_col(18, "mirroring_redo_queue", SqlType::Int, true),
                sys_col(19, "mirroring_redo_queue_type", SqlType::NVarChar(Some(60)), true),
                sys_col(20, "mirroring_end_of_log_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
                sys_col(21, "mirroring_replication_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
            ],
        )),
        ("SYS", "DATABASE_RECOVERY_STATUS") => Some((
            "__view_sys_database_recovery_status",
            vec![
                sys_col(1, "database_id", SqlType::Int, false),
                sys_col(2, "database_guid", SqlType::UniqueIdentifier, true),
                sys_col(3, "family_guid", SqlType::UniqueIdentifier, true),
                sys_col(4, "last_log_backup_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
                sys_col(5, "recovery_fork_guid", SqlType::UniqueIdentifier, true),
                sys_col(6, "fork_point_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
            ],
        )),
        ("SYS", "DESTINATION_DATA_SPACES") => Some((
            "__view_sys_destination_data_spaces",
            vec![
                sys_col(1, "partition_scheme_id", SqlType::Int, false),
                sys_col(2, "destination_id", SqlType::Int, false),
                sys_col(3, "data_space_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "DM_HADR_CLUSTER") => Some((
            "__view_sys_dm_hadr_cluster",
            vec![
                sys_col(1, "cluster_name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "quorum_type", SqlType::TinyInt, false),
                sys_col(3, "quorum_type_desc", SqlType::NVarChar(Some(50)), false),
                sys_col(4, "quorum_state", SqlType::TinyInt, false),
                sys_col(5, "quorum_state_desc", SqlType::NVarChar(Some(50)), false),
            ],
        )),
        ("SYS", "ASSEMBLY_MODULES") => Some((
            "__view_sys_assembly_modules",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "assembly_id", SqlType::Int, false),
                sys_col(3, "assembly_class", SqlType::NVarChar(Some(128)), false),
                sys_col(4, "assembly_method", SqlType::NVarChar(Some(128)), false),
                sys_col(5, "null_on_null_input", SqlType::Bit, false),
                sys_col(6, "execute_as_principal_id", SqlType::Int, true),
            ],
        )),
        ("SYS", "ASSEMBLY_TYPES") => Some((
            "__view_sys_assembly_types",
            vec![
                sys_col(1, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(2, "system_type_id", SqlType::TinyInt, false),
                sys_col(3, "user_type_id", SqlType::Int, false),
                sys_col(4, "schema_id", SqlType::Int, false),
                sys_col(5, "principal_id", SqlType::Int, true),
                sys_col(6, "max_length", SqlType::SmallInt, false),
                sys_col(7, "precision", SqlType::TinyInt, false),
                sys_col(8, "scale", SqlType::TinyInt, false),
                sys_col(9, "collation_name", SqlType::NVarChar(Some(128)), true),
                sys_col(10, "is_nullable", SqlType::Bit, true),
                sys_col(11, "is_user_defined", SqlType::Bit, false),
                sys_col(12, "is_assembly_type", SqlType::Bit, false),
                sys_col(13, "default_object_id", SqlType::Int, false),
                sys_col(14, "rule_object_id", SqlType::Int, false),
                sys_col(15, "assembly_id", SqlType::Int, false),
                sys_col(16, "assembly_class", SqlType::NVarChar(Some(128)), true),
                sys_col(17, "is_binary_ordered", SqlType::Bit, true),
                sys_col(18, "is_fixed_length", SqlType::Bit, true),
                sys_col(19, "prog_id", SqlType::NVarChar(Some(40)), true),
                sys_col(20, "assembly_qualified_name", SqlType::NVarChar(Some(4000)), true),
                sys_col(21, "is_table_type", SqlType::Bit, false),
            ],
        )),
        ("SYS", "DATABASE_FILESTREAM_OPTIONS") => Some((
            "__view_sys_database_filestream_options",
            vec![
                sys_col(1, "database_id", SqlType::Int, false),
                sys_col(2, "directory_name", SqlType::NVarChar(Some(255)), true),
                sys_col(3, "non_transacted_access", SqlType::TinyInt, false),
                sys_col(4, "non_transacted_access_desc", SqlType::NVarChar(Some(60)), false),
            ],
        )),
        ("SYS", "FILETABLES") => Some((
            "__view_sys_filetables",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "is_enabled", SqlType::Bit, false),
                sys_col(3, "directory_name", SqlType::VarChar(Some(255)), false),
                sys_col(4, "filename_collation_id", SqlType::Int, false),
                sys_col(5, "filename_collation_name", SqlType::NVarChar(Some(128)), true),
            ],
        )),
        ("SYS", "FILETABLE_SYSTEM_DEFINED_OBJECTS") => Some((
            "__view_sys_filetable_system_defined_objects",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "parent_object_id", SqlType::Int, false),
            ],
        )),
        ("SYS", "REGISTERED_SEARCH_PROPERTY_LISTS") => Some((
            "__view_sys_registered_search_property_lists",
            vec![
                sys_col(1, "property_list_id", SqlType::Int, false),
                sys_col(2, "name", SqlType::NVarChar(Some(128)), false),
                sys_col(3, "create_date", SqlType::DateTime, true),
                sys_col(4, "modify_date", SqlType::DateTime, true),
                sys_col(5, "principal_id", SqlType::Int, true),
            ],
        )),
        ("SYS", "SELECTIVE_XML_INDEX_PATHS") => Some((
            "__view_sys_selective_xml_index_paths",
            vec![
                sys_col(1, "object_id", SqlType::Int, false),
                sys_col(2, "index_id", SqlType::Int, false),
                sys_col(3, "path_id", SqlType::Int, false),
                sys_col(4, "path", SqlType::NVarChar(Some(4000)), true),
                sys_col(5, "name", SqlType::NVarChar(Some(128)), true),
                sys_col(6, "path_type", SqlType::TinyInt, true),
                sys_col(7, "path_type_desc", SqlType::NVarChar(Some(60)), true),
                sys_col(8, "xml_component_id", SqlType::Int, true),
                sys_col(9, "xquery_type_description", SqlType::NVarChar(Some(4000)), true),
                sys_col(10, "is_xquery_type_inferred", SqlType::Bit, true),
                sys_col(11, "xquery_max_length", SqlType::SmallInt, true),
                sys_col(12, "is_xquery_max_length_inferred", SqlType::Bit, true),
                sys_col(13, "is_node", SqlType::Bit, true),
            ],
        )),
        _ => None,
    }
}

fn sys_col(id: i32, name: &str, sql_type: SqlType, nullable: bool) -> ColumnCatalogMeta {
    ColumnCatalogMeta {
        column_id: id,
        name: name.to_string(),
        sql_type,
        nullable,
        is_identity: false,
        identity_seed: 1,
        identity_increment: 1,
        is_primary_key: false,
        is_computed: false,
        default_expr: None,
        collation_name: Some("SQL_Latin1_General_CP1_CI_AS".into()),
        masking_function: None,
    }
}
