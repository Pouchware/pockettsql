use super::*;

pub(super) fn create_catalog_tables(conn: &Connection) -> Result<(), SqlError> {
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


    Ok(())
}

pub(super) fn seed_sys_types(conn: &Connection) -> Result<(), SqlError> {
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

pub(super) fn seed_time_zones(conn: &Connection) -> Result<(), SqlError> {
    for tz in crate::tz::WINDOWS_TIME_ZONES {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_time_zone_info (name, current_utc_offset, is_currently_dst) VALUES (?1, ?2, 0)",
            params![tz.name, tz.current_utc_offset],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub(super) fn seed_principals(conn: &Connection) -> Result<(), SqlError> {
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

