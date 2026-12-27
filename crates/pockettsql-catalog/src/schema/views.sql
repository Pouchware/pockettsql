DROP VIEW IF EXISTS __view_sys_schemas;
CREATE VIEW __view_sys_schemas AS
SELECT name, schema_id, COALESCE(principal_id, CASE WHEN schema_id IN (3, 4) THEN schema_id ELSE 1 END) AS principal_id FROM __sys_schemas
UNION ALL
SELECT b.column1, b.column2, b.column2 FROM (VALUES
    ('guest', 2), ('db_owner', 16384), ('db_accessadmin', 16385), ('db_securityadmin', 16386), ('db_ddladmin', 16387),
    ('db_backupoperator', 16389), ('db_datareader', 16390), ('db_datawriter', 16391), ('db_denydatareader', 16392),
    ('db_denydatawriter', 16393)) b
WHERE NOT EXISTS (SELECT 1 FROM __sys_schemas o WHERE o.name = b.column1 COLLATE SQL_Latin1_General_CP1_CI_AS);

DROP VIEW IF EXISTS __view_sys_tables;
CREATE VIEW __view_sys_tables AS
SELECT *, CAST(NULL AS INTEGER) AS "history_retention_period", CAST(NULL AS INTEGER) AS "history_retention_period_unit", CAST(NULL AS TEXT) AS "history_retention_period_unit_desc", 0 AS "is_node", 0 AS "is_edge", CAST(NULL AS INTEGER) AS "data_retention_period", CAST(NULL AS INTEGER) AS "data_retention_period_unit", CAST(NULL AS TEXT) AS "data_retention_period_unit_desc", 0 AS "ledger_type", 'NON_LEDGER_TABLE' AS "ledger_type_desc", CAST(NULL AS INTEGER) AS "ledger_view_id", 0 AS "is_dropped_ledger_table"
FROM (
SELECT
    t.name AS name,
    t.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    t.schema_id AS schema_id,
    0 AS parent_object_id,
    ('U ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'USER_TABLE' AS type_desc,
    t.create_date AS create_date,
    t.modify_date AS modify_date,
    EXISTS(SELECT 1 FROM __sys_shipped p WHERE p.object_id = t.object_id) AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published,
    0 AS lob_data_space_id,
    CAST(NULL AS INTEGER) AS filestream_data_space_id,
    COALESCE((SELECT MAX(c.column_id) FROM __sys_columns c WHERE c.object_id = t.object_id), 0) AS max_column_id_used,
    0 AS lock_on_bulk_load,
    1 AS uses_ansi_nulls,
    0 AS is_replicated,
    0 AS has_replication_filter,
    0 AS is_merge_published,
    0 AS is_sync_tran_subscribed,
    0 AS has_unchecked_assembly_data,
    0 AS text_in_row_limit,
    0 AS large_value_types_out_of_row,
    EXISTS(SELECT 1 FROM __sys_captures k WHERE k.source_object_id = t.object_id) AS is_tracked_by_cdc,
    0 AS lock_escalation,
    'TABLE' AS lock_escalation_desc,
    0 AS is_filetable,
    0 AS durability,
    'SCHEMA_AND_DATA' AS durability_desc,
    0 AS is_memory_optimized,
    CASE v.object_id=t.object_id WHEN 1 THEN 2 WHEN 0 THEN 1 ELSE 0 END AS temporal_type,
    CASE v.object_id=t.object_id WHEN 1 THEN 'SYSTEM_VERSIONED_TEMPORAL_TABLE' WHEN 0 THEN 'HISTORY_TABLE'
        ELSE 'NON_TEMPORAL_TABLE' END AS temporal_type_desc,
    CASE WHEN v.object_id=t.object_id THEN v.history_object_id END AS history_table_id,
    0 AS is_remote_data_archive_enabled,
    0 AS is_external
FROM __sys_tables t
LEFT JOIN __sys_temporal_tables v ON v.enabled = 1 AND (v.object_id = t.object_id OR v.history_object_id = t.object_id)
WHERE t.is_user_table = 1 AND tsql_can_see_object(t.object_id) = 1
);

DROP VIEW IF EXISTS __view_sys_objects;
CREATE VIEW __view_sys_objects AS
SELECT
    t.name AS name,
    t.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    t.schema_id AS schema_id,
    0 AS parent_object_id,
    ('U ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'USER_TABLE' AS type_desc,
    t.create_date AS create_date,
    t.modify_date AS modify_date,
    EXISTS(SELECT 1 FROM __sys_shipped p WHERE p.object_id = t.object_id) AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published
FROM __sys_tables t
UNION ALL
SELECT
    m.name AS name,
    m.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    m.schema_id AS schema_id,
    COALESCE(tr.parent_object_id, 0) AS parent_object_id,
    (CASE m.object_type
        WHEN 'P' THEN 'P '
        WHEN 'V' THEN 'V '
        WHEN 'IF' THEN 'IF'
        WHEN 'TF' THEN 'TF'
        WHEN 'TR' THEN 'TR'
        WHEN 'D' THEN 'D '
        WHEN 'R' THEN 'R '
        ELSE 'FN'
    END COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    CASE m.object_type
        WHEN 'P' THEN 'SQL_STORED_PROCEDURE'
        WHEN 'V' THEN 'VIEW'
        WHEN 'IF' THEN 'SQL_INLINE_TABLE_VALUED_FUNCTION'
        WHEN 'TF' THEN 'SQL_TABLE_VALUED_FUNCTION'
        WHEN 'TR' THEN 'SQL_TRIGGER'
        WHEN 'D' THEN 'DEFAULT_CONSTRAINT'
        WHEN 'R' THEN 'RULE'
        ELSE 'SQL_SCALAR_FUNCTION'
    END AS type_desc,
    m.create_date AS create_date,
    m.modify_date AS modify_date,
    EXISTS(SELECT 1 FROM __sys_shipped p WHERE p.object_id = m.object_id) AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published
FROM __sys_modules m
LEFT JOIN __sys_triggers tr ON tr.object_id = m.object_id
UNION ALL
SELECT
    cc.name AS name,
    cc.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    t.schema_id AS schema_id,
    cc.parent_object_id AS parent_object_id,
    ('C ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'CHECK_CONSTRAINT' AS type_desc,
    t.create_date AS create_date,
    t.modify_date AS modify_date,
    0 AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published
FROM __sys_check_constraints cc
JOIN __sys_tables t ON t.object_id = cc.parent_object_id
UNION ALL
SELECT
    f.name AS name,
    f.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    t.schema_id AS schema_id,
    f.parent_object_id AS parent_object_id,
    ('F ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'FOREIGN_KEY_CONSTRAINT' AS type_desc,
    t.create_date AS create_date,
    t.modify_date AS modify_date,
    0 AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published
FROM __sys_fks f
JOIN __sys_tables t ON t.object_id = f.parent_object_id
UNION ALL
SELECT
    i.name AS name,
    (500000000 + i.object_id * 100 + i.index_id) AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    t.schema_id AS schema_id,
    i.object_id AS parent_object_id,
    ((CASE WHEN i.is_primary_key = 1 THEN 'PK' ELSE 'UQ' END) COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    CASE WHEN i.is_primary_key = 1 THEN 'PRIMARY_KEY_CONSTRAINT' ELSE 'UNIQUE_CONSTRAINT' END AS type_desc,
    t.create_date AS create_date,
    t.modify_date AS modify_date,
    EXISTS(SELECT 1 FROM __sys_shipped p WHERE p.object_id = i.object_id) AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published
FROM __sys_indexes i
JOIN __sys_tables t ON t.object_id = i.object_id
WHERE i.is_primary_key = 1 OR i.is_unique_constraint = 1
UNION ALL
SELECT
    COALESCE(c.default_constraint_name, 'DF_' || t.name || '_' || c.name) AS name,
    (1000000000 + c.object_id * 1000 + c.column_id) AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    t.schema_id AS schema_id,
    c.object_id AS parent_object_id,
    ('D ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'DEFAULT_CONSTRAINT' AS type_desc,
    t.create_date AS create_date,
    t.modify_date AS modify_date,
    EXISTS(SELECT 1 FROM __sys_shipped p WHERE p.object_id = c.object_id) AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published
FROM __sys_columns c
JOIN __sys_tables t ON t.object_id = c.object_id
WHERE c.default_expr IS NOT NULL
UNION ALL
SELECT
    s.name AS name,
    s.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    s.schema_id AS schema_id,
    0 AS parent_object_id,
    ('SO' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'SEQUENCE_OBJECT' AS type_desc,
    '' AS create_date,
    '' AS modify_date,
    0 AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published
FROM __sys_sequences s
UNION ALL
SELECT
    sy.name AS name,
    sy.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    sy.schema_id AS schema_id,
    0 AS parent_object_id,
    ('SN' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'SYNONYM' AS type_desc,
    sy.create_date AS create_date,
    sy.modify_date AS modify_date,
    0 AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published
FROM __sys_synonyms sy
UNION ALL
SELECT
    sq.name AS name,
    sq.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    sq.schema_id AS schema_id,
    0 AS parent_object_id,
    ('SQ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'SERVICE_QUEUE' AS type_desc,
    '' AS create_date,
    '' AS modify_date,
    0 AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published
FROM __sys_service_queues sq;

DROP VIEW IF EXISTS __view_sys_columns;
CREATE VIEW __view_sys_columns AS
SELECT
    c.object_id AS object_id,
    c.name AS name,
    c.column_id AS column_id,
    c.system_type_id AS system_type_id,
    COALESCE(c.user_type_id, c.system_type_id) AS user_type_id,
    c.max_length AS max_length,
    c.precision AS precision,
    c.scale AS scale,
    c.collation_name AS collation_name,
    c.is_nullable AS is_nullable,
    c.system_type_id IN (98, 165, 167, 173, 175, 231, 239) AS is_ansi_padded,
    c.is_rowguidcol AS is_rowguidcol,
    c.is_identity AS is_identity,
    c.is_computed AS is_computed,
    0 AS is_filestream,
    0 AS is_replicated,
    0 AS is_non_sql_subscribed,
    0 AS is_merge_published,
    0 AS is_dts_replicated,
    0 AS is_xml_document,
    0 AS xml_collection_id,
    CASE
        WHEN c.is_computed = 0 AND c.default_expr IS NOT NULL AND COALESCE(c.default_constraint_name, '') LIKE '__pql_df_bind_%'
            THEN CAST(substr(
                substr(c.default_constraint_name, 15 + instr(substr(c.default_constraint_name, 15), '_')),
                1,
                instr(substr(c.default_constraint_name, 15 + instr(substr(c.default_constraint_name, 15), '_')), '_') - 1
            ) AS INTEGER)
        WHEN c.is_computed = 0 AND c.default_expr IS NOT NULL
            THEN (1000000000 + c.object_id * 1000 + c.column_id)
        ELSE 0
    END AS default_object_id,
    COALESCE((
        SELECT CAST(substr(
            substr(cc.name, 15 + instr(substr(cc.name, 15), '_')),
            1,
            instr(substr(cc.name, 15 + instr(substr(cc.name, 15), '_')), '_') - 1
        ) AS INTEGER)
        FROM __sys_check_constraints cc
        WHERE cc.parent_object_id = c.object_id
          AND cc.parent_column_id = c.column_id
          AND cc.name LIKE '__pql_rl_bind_%'
        LIMIT 1
    ), 0) AS rule_object_id,
    c.is_sparse AS is_sparse,
    0 AS is_column_set,
    c.generated_always_type AS generated_always_type,
    CASE c.generated_always_type WHEN 1 THEN 'AS_ROW_START' WHEN 2 THEN 'AS_ROW_END' ELSE 'NOT_APPLICABLE' END AS generated_always_type_desc,
    c.encryption_type AS encryption_type,
    c.encryption_type_desc AS encryption_type_desc,
    c.encryption_algorithm_name AS encryption_algorithm_name,
    c.column_encryption_key_id AS column_encryption_key_id,
    CAST(NULL AS TEXT) AS column_encryption_key_database_name,
    c.is_hidden AS is_hidden,
    CASE WHEN c.masking_function IS NOT NULL THEN 1 ELSE 0 END AS is_masked,
    CAST(NULL AS INTEGER) AS graph_type,
    CAST(NULL AS TEXT) AS graph_type_desc,
    0 AS is_data_deletion_filter_column,
    CAST(NULL AS INTEGER) AS ledger_view_column_type,
    CAST(NULL AS TEXT) AS ledger_view_column_type_desc,
    0 AS is_dropped_ledger_column,
    CASE WHEN c.system_type_id = 245 AND c.max_length > 0 THEN c.max_length / 4 ELSE NULL END AS vector_dimensions,
    CASE WHEN c.system_type_id = 245 THEN 0 ELSE NULL END AS vector_base_type,
    CASE WHEN c.system_type_id = 245 THEN 'float32' ELSE NULL END AS vector_base_type_desc
FROM __sys_columns c;

DROP VIEW IF EXISTS __view_sys_types;
CREATE VIEW __view_sys_types AS
SELECT name, system_type_id, user_type_id, schema_id, CAST(NULL AS INTEGER) AS principal_id,
       max_length, precision, scale,
       CASE WHEN system_type_id IN (175, 167, 239, 231, 35, 99) THEN (SELECT collation_name FROM __sys_databases_cache WHERE name = tsql_db_name()) ELSE NULL END AS collation_name,
       is_nullable, 0 AS is_user_defined, 0 AS is_assembly_type,
       0 AS default_object_id, 0 AS rule_object_id, 0 AS is_table_type
FROM (
    SELECT name, system_type_id, user_type_id, 4 AS schema_id, max_length, precision,
           CASE WHEN user_type_id IN (106, 108) THEN 38 ELSE scale END AS scale,
           CASE WHEN user_type_id IN (189, 256) THEN 0 ELSE is_nullable END AS is_nullable
    FROM __sys_types
)
UNION ALL
SELECT at.name AS name, at.system_type_id AS system_type_id, at.user_type_id AS user_type_id,
       at.schema_id AS schema_id, NULL AS principal_id,
       at.max_length AS max_length, at.precision AS precision, at.scale AS scale,
       CASE WHEN at.system_type_id IN (175, 167, 239, 231, 35, 99) THEN (SELECT collation_name FROM __sys_databases_cache WHERE name = tsql_db_name()) ELSE NULL END AS collation_name,
       at.is_nullable AS is_nullable, 1 AS is_user_defined, 0 AS is_assembly_type,
       0 AS default_object_id, 0 AS rule_object_id, 0 AS is_table_type
FROM __sys_alias_types at
WHERE tsql_can_see_type(at.user_type_id, at.schema_id, 1) = 1
UNION ALL
SELECT tt.name AS name, 243 AS system_type_id, tt.type_table_object_id AS user_type_id,
       tt.schema_id AS schema_id, NULL AS principal_id,
       -1 AS max_length, 0 AS precision, 0 AS scale,
       NULL AS collation_name,
       0 AS is_nullable, 1 AS is_user_defined, 0 AS is_assembly_type,
       0 AS default_object_id, 0 AS rule_object_id, 1 AS is_table_type
FROM __sys_table_types tt
WHERE tsql_can_see_type(tt.type_table_object_id, tt.schema_id, 1) = 1;

DROP VIEW IF EXISTS __view_sys_indexes;
CREATE VIEW __view_sys_indexes AS
SELECT *, CAST(NULL AS INTEGER) AS "is_ignored_in_optimization", CAST(NULL AS INTEGER) AS "compression_delay", CAST(NULL AS INTEGER) AS "suppress_dup_key_messages", CAST(NULL AS INTEGER) AS "optimize_for_sequential_key"
FROM (
SELECT object_id, name, index_id,
       COALESCE(kind, CASE WHEN COALESCE(is_clustered,is_primary_key) = 1 THEN 1 ELSE 2 END) AS type,
       CASE WHEN kind = 3 THEN 'XML' WHEN kind = 4 THEN 'SPATIAL' ELSE
           CASE WHEN COALESCE(is_clustered,is_primary_key) = 1 THEN 'CLUSTERED' ELSE 'NONCLUSTERED' END
           || CASE WHEN kind IS NULL THEN '' ELSE ' COLUMNSTORE' END END AS type_desc,
       is_unique,
       COALESCE(partition_scheme + 65600, 1) AS data_space_id,
       ignore_dup_key,
       is_primary_key,
       is_unique_constraint,
       0 AS fill_factor,
       0 AS is_padded,
       is_disabled,
       0 AS is_hypothetical,
       1 AS allow_row_locks,
       1 AS allow_page_locks,
       has_filter,
       COALESCE(tsql_filter, filter_definition) AS filter_definition,
       0 AS auto_created
FROM __sys_indexes
WHERE tsql_can_see_object(object_id) = 1
UNION ALL
SELECT t.object_id, NULL, 0, 0, 'HEAP', 0, COALESCE(t.partition_scheme + 65600, 1), 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, NULL, 0
FROM __sys_tables t
WHERE t.is_user_table=1 AND tsql_can_see_object(t.object_id) = 1 AND NOT EXISTS (
    SELECT 1 FROM __sys_indexes i WHERE i.object_id=t.object_id
        AND COALESCE(i.is_clustered,i.is_primary_key)=1
)
);

DROP VIEW IF EXISTS __view_sys_stats;
CREATE VIEW __view_sys_stats AS
SELECT *, CAST(NULL AS INTEGER) AS "auto_drop"
FROM (
SELECT object_id, name, index_id AS stats_id,
       0 AS auto_created, 0 AS user_created, 0 AS no_recompute,
       has_filter, COALESCE(tsql_filter, filter_definition) AS filter_definition,
       0 AS is_temporary, 0 AS is_incremental, 0 AS has_persisted_sample,
       0 AS stats_generation_method, 'NO_METHOD' AS stats_generation_method_desc
FROM __sys_indexes WHERE kind IS NULL OR kind NOT IN (3, 4)
UNION ALL
SELECT object_id, name, stats_id,
       0 AS auto_created, 1 AS user_created, 0 AS no_recompute,
       0 AS has_filter, CAST(NULL AS TEXT) AS filter_definition,
       0 AS is_temporary, 0 AS is_incremental, 0 AS has_persisted_sample,
       0 AS stats_generation_method, 'NO_METHOD' AS stats_generation_method_desc
FROM __sys_user_stats
);

DROP VIEW IF EXISTS __view_sys_foreign_keys;
CREATE VIEW __view_sys_foreign_keys AS
SELECT f.name AS name,
       f.object_id AS object_id,
       CAST(NULL AS INTEGER) AS principal_id,
       COALESCE(t.schema_id, 1) AS schema_id,
       f.parent_object_id AS parent_object_id,
       ('F ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
       'FOREIGN_KEY_CONSTRAINT' AS type_desc,
       COALESCE(t.create_date, '2026-01-01 00:00:00') AS create_date,
       COALESCE(t.modify_date, '2026-01-01 00:00:00') AS modify_date,
       0 AS is_ms_shipped,
       0 AS is_published,
       0 AS is_schema_published,
       f.referenced_object_id AS referenced_object_id,
       f.key_index_id AS key_index_id,
       f.is_disabled AS is_disabled,
       0 AS is_not_for_replication,
       f.is_not_trusted AS is_not_trusted,
       f.delete_referential_action AS delete_referential_action,
       CASE f.delete_referential_action WHEN 1 THEN 'CASCADE' WHEN 2 THEN 'SET_NULL' WHEN 3 THEN 'SET_DEFAULT' ELSE 'NO_ACTION' END AS delete_referential_action_desc,
       f.update_referential_action AS update_referential_action,
       CASE f.update_referential_action WHEN 1 THEN 'CASCADE' WHEN 2 THEN 'SET_NULL' WHEN 3 THEN 'SET_DEFAULT' ELSE 'NO_ACTION' END AS update_referential_action_desc,
       EXISTS(SELECT 1 FROM __sys_generated_names g WHERE g.name=f.name AND g.parent_object_id=f.parent_object_id) AS is_system_named
FROM __sys_fks f
LEFT JOIN __sys_tables t ON t.object_id = f.parent_object_id
WHERE tsql_can_see_object(f.parent_object_id) = 1;

DROP VIEW IF EXISTS __view_sys_databases;
CREATE VIEW __view_sys_databases AS
SELECT *, CAST(NULL AS INTEGER) AS "is_data_retention_enabled", CAST(NULL AS INTEGER) AS "is_change_feed_enabled"
FROM (
SELECT name, database_id, CAST(NULL AS INTEGER) AS source_database_id,
       create_date, CASE WHEN tsql_db_option(name, 'state', 0) <> 6 THEN collation_name END AS collation_name,
       compatibility_level, X'01' AS owner_sid,
       tsql_db_option(name, 'user_access', 0) AS user_access,
       CASE tsql_db_option(name, 'user_access', 0) WHEN 1 THEN 'SINGLE_USER' WHEN 2 THEN 'RESTRICTED_USER' ELSE 'MULTI_USER' END AS user_access_desc,
       tsql_db_option(name, 'is_read_only', 0) AS is_read_only, tsql_db_option(name, 'is_auto_close_on', 0) AS is_auto_close_on, tsql_db_option(name, 'is_auto_shrink_on', 0) AS is_auto_shrink_on,
       tsql_db_option(name, 'state', 0) AS state,
       CASE tsql_db_option(name, 'state', 0) WHEN 6 THEN 'OFFLINE' WHEN 5 THEN 'EMERGENCY' ELSE 'ONLINE' END AS state_desc,
       0 AS is_in_standby,
       0 AS is_cleanly_shutdown, tsql_db_option(name, 'is_supplemental_logging_enabled', 0) AS is_supplemental_logging_enabled,
       tsql_db_option(name, 'snapshot_isolation_state', lower(name) IN ('master', 'msdb')) AS snapshot_isolation_state,
       CASE tsql_db_option(name, 'snapshot_isolation_state', lower(name) IN ('master', 'msdb')) WHEN 1 THEN 'ON' ELSE 'OFF' END AS snapshot_isolation_state_desc,
       tsql_db_option(name, 'is_read_committed_snapshot_on', 0) AS is_read_committed_snapshot_on,
       tsql_db_option(name, 'recovery_model', CASE WHEN lower(name) IN ('master', 'tempdb', 'msdb') THEN 3 ELSE 1 END) AS recovery_model,
       CASE tsql_db_option(name, 'recovery_model', CASE WHEN lower(name) IN ('master', 'tempdb', 'msdb') THEN 3 ELSE 1 END) WHEN 1 THEN 'FULL' WHEN 2 THEN 'BULK_LOGGED' ELSE 'SIMPLE' END AS recovery_model_desc,
       tsql_db_option(name, 'page_verify_option', 2) AS page_verify_option,
       CASE tsql_db_option(name, 'page_verify_option', 2) WHEN 0 THEN 'NONE' WHEN 1 THEN 'TORN_PAGE_DETECTION' ELSE 'CHECKSUM' END AS page_verify_option_desc,
       tsql_db_option(name, 'is_auto_create_stats_on', 1) AS is_auto_create_stats_on, tsql_db_option(name, 'is_auto_create_stats_incremental_on', 0) AS is_auto_create_stats_incremental_on,
       tsql_db_option(name, 'is_auto_update_stats_on', 1) AS is_auto_update_stats_on, tsql_db_option(name, 'is_auto_update_stats_async_on', 0) AS is_auto_update_stats_async_on,
       tsql_db_option(name, 'is_ansi_null_default_on', 0) AS is_ansi_null_default_on, tsql_db_option(name, 'is_ansi_nulls_on', 0) AS is_ansi_nulls_on,
       tsql_db_option(name, 'is_ansi_padding_on', 0) AS is_ansi_padding_on, tsql_db_option(name, 'is_ansi_warnings_on', 0) AS is_ansi_warnings_on,
       tsql_db_option(name, 'is_arithabort_on', 0) AS is_arithabort_on, tsql_db_option(name, 'is_concat_null_yields_null_on', 0) AS is_concat_null_yields_null_on,
       tsql_db_option(name, 'is_numeric_roundabort_on', 0) AS is_numeric_roundabort_on, tsql_db_option(name, 'is_quoted_identifier_on', 0) AS is_quoted_identifier_on,
       tsql_db_option(name, 'is_recursive_triggers_on', 0) AS is_recursive_triggers_on, tsql_db_option(name, 'is_cursor_close_on_commit_on', 0) AS is_cursor_close_on_commit_on,
       tsql_db_option(name, 'is_local_cursor_default', 0) AS is_local_cursor_default, lower(name) NOT IN ('master', 'tempdb', 'model') AS is_fulltext_enabled,
       tsql_db_option(name, 'is_trustworthy_on', lower(name) = 'msdb') AS is_trustworthy_on, tsql_db_option(name, 'is_db_chaining_on', lower(name) IN ('master', 'tempdb', 'msdb')) AS is_db_chaining_on,
       tsql_db_option(name, 'is_parameterization_forced', 0) AS is_parameterization_forced, 0 AS is_master_key_encrypted_by_server,
       tsql_db_option(name, 'is_query_store_on', NOT lower(name) IN ('master', 'tempdb', 'msdb')) AS is_query_store_on, 0 AS is_published, 0 AS is_subscribed,
       0 AS is_merge_published, 0 AS is_distributor, 0 AS is_sync_with_backup,
       NULL AS service_broker_guid, tsql_db_option(name, 'is_broker_enabled', lower(name) NOT IN ('master', 'model')) AS is_broker_enabled,
       0 AS log_reuse_wait, 'NOTHING' AS log_reuse_wait_desc,
       tsql_db_option(name, 'is_date_correlation_on', 0) AS is_date_correlation_on, tsql_db_option(name, 'is_cdc_enabled', 0) AS is_cdc_enabled,
       tsql_db_option(name, 'is_encrypted', 0) AS is_encrypted, tsql_db_option(name, 'is_honor_broker_priority_on', 0) AS is_honor_broker_priority_on,
       NULL AS replica_id, NULL AS group_database_id, NULL AS resource_pool_id,
       NULL AS default_language_lcid, NULL AS default_language_name,
       NULL AS default_fulltext_language_lcid, NULL AS default_fulltext_language_name,
       NULL AS is_nested_triggers_on, NULL AS is_transform_noise_words_on,
       NULL AS two_digit_year_cutoff,
       0 AS containment, 'NONE' AS containment_desc,
       tsql_db_option(name, 'target_recovery_time_in_seconds', CASE WHEN lower(name) = 'master' THEN 0 ELSE 60 END) AS target_recovery_time_in_seconds,
       tsql_db_option(name, 'delayed_durability', 0) AS delayed_durability,
       CASE tsql_db_option(name, 'delayed_durability', 0) WHEN 1 THEN 'ALLOWED' WHEN 2 THEN 'FORCED' ELSE 'DISABLED' END AS delayed_durability_desc,
       tsql_db_option(name, 'is_memory_optimized_elevate_to_snapshot_on', 0) AS is_memory_optimized_elevate_to_snapshot_on,
       0 AS is_federation_member, 0 AS is_remote_data_archive_enabled,
       tsql_db_option(name, 'is_mixed_page_allocation_on', lower(name) IN ('master', 'model', 'msdb')) AS is_mixed_page_allocation_on, tsql_db_option(name, 'is_temporal_history_retention_enabled', 1) AS is_temporal_history_retention_enabled,
       0 AS catalog_collation_type, 'DATABASE_DEFAULT' AS catalog_collation_type_desc,
       name AS physical_database_name,
       0 AS is_result_set_caching_on, tsql_db_option(name, 'is_accelerated_database_recovery_on', 0) AS is_accelerated_database_recovery_on,
       0 AS is_tempdb_spill_to_remote_store, 0 AS is_stale_page_detection_on,
       1 AS is_memory_optimized_enabled, 0 AS is_ledger_on
FROM __sys_databases_cache
);

DROP VIEW IF EXISTS __view_sys_syslanguages;
CREATE VIEW __view_sys_syslanguages AS
SELECT 0 AS langid, 'mdy' AS dateformat, 7 AS datefirst, 0 AS upgrade, 'us_english' AS name, 'English' AS alias, 'January,February,March,April,May,June,July,August,September,October,November,December' AS months, 'Jan,Feb,Mar,Apr,May,Jun,Jul,Aug,Sep,Oct,Nov,Dec' AS shortmonths, 'Monday,Tuesday,Wednesday,Thursday,Friday,Saturday,Sunday' AS days, 1033 AS lcid, 1033 AS msglangid
UNION ALL SELECT 1, 'dmy', 1, 0, 'Deutsch', 'German', 'Januar,Februar,März,April,Mai,Juni,Juli,August,September,Oktober,November,Dezember', 'Jan,Feb,Mär,Apr,Mai,Jun,Jul,Aug,Sep,Okt,Nov,Dez', 'Montag,Dienstag,Mittwoch,Donnerstag,Freitag,Samstag,Sonntag', 1031, 1031
UNION ALL SELECT 2, 'dmy', 1, 0, 'Français', 'French', 'janvier,février,mars,avril,mai,juin,juillet,août,septembre,octobre,novembre,décembre', 'janv,févr,mars,avr,mai,juin,juil,août,sept,oct,nov,déc', 'lundi,mardi,mercredi,jeudi,vendredi,samedi,dimanche', 1036, 1036
UNION ALL SELECT 3, 'ymd', 7, 0, '日本語', 'Japanese', '01,02,03,04,05,06,07,08,09,10,11,12', '01,02,03,04,05,06,07,08,09,10,11,12', '月曜日,火曜日,水曜日,木曜日,金曜日,土曜日,日曜日', 1041, 1041
UNION ALL SELECT 4, 'dmy', 1, 0, 'Dansk', 'Danish', 'januar,februar,marts,april,maj,juni,juli,august,september,oktober,november,december', 'jan,feb,mar,apr,maj,jun,jul,aug,sep,okt,nov,dec', 'mandag,tirsdag,onsdag,torsdag,fredag,lørdag,søndag', 1030, 1030
UNION ALL SELECT 5, 'dmy', 1, 0, 'Español', 'Spanish', 'Enero,Febrero,Marzo,Abril,Mayo,Junio,Julio,Agosto,Septiembre,Octubre,Noviembre,Diciembre', 'Ene,Feb,Mar,Abr,May,Jun,Jul,Ago,Sep,Oct,Nov,Dic', 'Lunes,Martes,Miércoles,Jueves,Viernes,Sábado,Domingo', 3082, 3082
UNION ALL SELECT 6, 'dmy', 1, 0, 'Italiano', 'Italian', 'gennaio,febbraio,marzo,aprile,maggio,giugno,luglio,agosto,settembre,ottobre,novembre,dicembre', 'gen,feb,mar,apr,mag,giu,lug,ago,set,ott,nov,dic', 'lunedì,martedì,mercoledì,giovedì,venerdì,sabato,domenica', 1040, 1040
UNION ALL SELECT 7, 'dmy', 1, 0, 'Nederlands', 'Dutch', 'januari,februari,maart,april,mei,juni,juli,augustus,september,oktober,november,december', 'jan,feb,mrt,apr,mei,jun,jul,aug,sep,okt,nov,dec', 'maandag,dinsdag,woensdag,donderdag,vrijdag,zaterdag,zondag', 1043, 1043
UNION ALL SELECT 8, 'dmy', 1, 0, 'Norsk', 'Norwegian', 'januar,februar,mars,april,mai,juni,juli,august,september,oktober,november,desember', 'jan,feb,mar,apr,mai,jun,jul,aug,sep,okt,nov,des', 'mandag,tirsdag,onsdag,torsdag,fredag,lørdag,søndag', 2068, 2068
UNION ALL SELECT 9, 'dmy', 7, 0, 'Português', 'Portuguese', 'janeiro,fevereiro,março,abril,maio,junho,julho,agosto,setembro,outubro,novembro,dezembro', 'jan,fev,mar,abr,mai,jun,jul,ago,set,out,nov,dez', 'segunda-feira,terça-feira,quarta-feira,quinta-feira,sexta-feira,sábado,domingo', 2070, 2070
UNION ALL SELECT 10, 'dmy', 1, 0, 'Suomi', 'Finnish', 'tammikuuta,helmikuuta,maaliskuuta,huhtikuuta,toukokuuta,kesäkuuta,heinäkuuta,elokuuta,syyskuuta,lokakuuta,marraskuuta,joulukuuta', 'tammi,helmi,maalis,huhti,touko,kesä,heinä,elo,syys,loka,marras,joulu', 'maanantai,tiistai,keskiviikko,torstai,perjantai,lauantai,sunnuntai', 1035, 1035
UNION ALL SELECT 11, 'ymd', 1, 0, 'Svenska', 'Swedish', 'januari,februari,mars,april,maj,juni,juli,augusti,september,oktober,november,december', 'jan,feb,mar,apr,maj,jun,jul,aug,sep,okt,nov,dec', 'måndag,tisdag,onsdag,torsdag,fredag,lördag,söndag', 1053, 1053
UNION ALL SELECT 12, 'dmy', 1, 0, 'čeština', 'Czech', 'leden,únor,březen,duben,květen,červen,červenec,srpen,září,říjen,listopad,prosinec', 'I,II,III,IV,V,VI,VII,VIII,IX,X,XI,XII', 'pondělí,úterý,středa,čtvrtek,pátek,sobota,neděle', 1029, 1029
UNION ALL SELECT 13, 'ymd', 1, 0, 'magyar', 'Hungarian', 'január,február,március,április,május,június,július,augusztus,szeptember,október,november,december', 'jan,febr,márc,ápr,máj,jún,júl,aug,szept,okt,nov,dec', 'hétfő,kedd,szerda,csütörtök,péntek,szombat,vasárnap', 1038, 1038
UNION ALL SELECT 14, 'dmy', 1, 0, 'polski', 'Polish', 'styczeń,luty,marzec,kwiecień,maj,czerwiec,lipiec,sierpień,wrzesień,październik,listopad,grudzień', 'I,II,III,IV,V,VI,VII,VIII,IX,X,XI,XII', 'poniedziałek,wtorek,środa,czwartek,piątek,sobota,niedziela', 1045, 1045
UNION ALL SELECT 15, 'dmy', 1, 0, 'română', 'Romanian', 'ianuarie,februarie,martie,aprilie,mai,iunie,iulie,august,septembrie,octombrie,noiembrie,decembrie', 'Ian,Feb,Mar,Apr,Mai,Iun,Iul,Aug,Sep,Oct,Nov,Dec', 'luni,marţi,miercuri,joi,vineri,sîmbătă,duminică', 1048, 1048
UNION ALL SELECT 16, 'ymd', 1, 0, 'hrvatski', 'Croatian', 'siječanj,veljača,ožujak,travanj,svibanj,lipanj,srpanj,kolovoz,rujan,listopad,studeni,prosinac', 'sij,vel,ožu,tra,svi,lip,srp,kol,ruj,lis,stu,pro', 'ponedjeljak,utorak,srijeda,četvrtak,petak,subota,nedjelja', 1050, 1050
UNION ALL SELECT 17, 'dmy', 1, 0, 'slovenčina', 'Slovak', 'január,február,marec,apríl,máj,jún,júl,august,september,október,november,december', 'I,II,III,IV,V,VI,VII,VIII,IX,X,XI,XII', 'pondelok,utorok,streda,štvrtok,piatok,sobota,nedeľa', 1051, 1051
UNION ALL SELECT 18, 'dmy', 1, 0, 'slovenski', 'Slovenian', 'januar,februar,marec,april,maj,junij,julij,avgust,september,oktober,november,december', 'jan,feb,mar,apr,maj,jun,jul,avg,sept,okt,nov,dec', 'ponedeljek,torek,sreda,četrtek,petek,sobota,nedelja', 1060, 1060
UNION ALL SELECT 19, 'dmy', 1, 0, 'ελληνικά', 'Greek', 'Ιανουαρίου,Φεβρουαρίου,Μαρτίου,Απριλίου,Μα_ου,Ιουνίου,Ιουλίου,Αυγούστου,Σεπτεμβρίου,Οκτωβρίου,Νοεμβρίου,Δεκεμβρίου', 'Ιαν,Φεβ,Μαρ,Απρ,Μαϊ,Ιουν,Ιουλ,Αυγ,Σεπ,Οκτ,Νοε,Δεκ', 'Δευτέρα,Τρίτη,Τετάρτη,Πέμπτη,Παρασκευή,Σάββατο,Κυριακή', 1032, 1032
UNION ALL SELECT 20, 'dmy', 1, 0, 'български', 'Bulgarian', 'януари,февруари,март,април,май,юни,юли,август,септември,октомври,ноември,декември', 'януари,февруари,март,април,май,юни,юли,август,септември,октомври,ноември,декември', 'понеделник,вторник,сряда,четвъртък,петък,събота,неделя', 1026, 1026
UNION ALL SELECT 21, 'dmy', 1, 0, 'русский', 'Russian', 'Январь,Февраль,Март,Апрель,Май,Июнь,Июль,Август,Сентябрь,Октябрь,Ноябрь,Декабрь', 'янв,фев,мар,апр,май,июн,июл,авг,сен,окт,ноя,дек', 'понедельник,вторник,среда,четверг,пятница,суббота,воскресенье', 1049, 1049
UNION ALL SELECT 22, 'dmy', 1, 0, 'Türkçe', 'Turkish', 'Ocak,Şubat,Mart,Nisan,Mayıs,Haziran,Temmuz,Ağustos,Eylül,Ekim,Kasım,Aralık', 'Oca,Şub,Mar,Nis,May,Haz,Tem,Ağu,Eyl,Eki,Kas,Ara', 'Pazartesi,Salı,Çarşamba,Perşembe,Cuma,Cumartesi,Pazar', 1055, 1055
UNION ALL SELECT 23, 'dmy', 1, 0, 'British', 'British English', 'January,February,March,April,May,June,July,August,September,October,November,December', 'Jan,Feb,Mar,Apr,May,Jun,Jul,Aug,Sep,Oct,Nov,Dec', 'Monday,Tuesday,Wednesday,Thursday,Friday,Saturday,Sunday', 2057, 1033
UNION ALL SELECT 24, 'dmy', 1, 0, 'eesti', 'Estonian', 'jaanuar,veebruar,märts,aprill,mai,juuni,juuli,august,september,oktoober,november,detsember', 'jaan,veebr,märts,apr,mai,juuni,juuli,aug,sept,okt,nov,dets', 'esmaspäev,teisipäev,kolmapäev,neljapäev,reede,laupäev,pühapäev', 1061, 1061
UNION ALL SELECT 25, 'ymd', 1, 0, 'latviešu', 'Latvian', 'janvāris,februāris,marts,aprīlis,maijs,jūnijs,jūlijs,augusts,septembris,oktobris,novembris,decembris', 'jan,feb,mar,apr,mai,jūn,jūl,aug,sep,okt,nov,dec', 'pirmdiena,otrdiena,trešdiena,ceturtdiena,piektdiena,sestdiena,svētdiena', 1062, 1062
UNION ALL SELECT 26, 'ymd', 1, 0, 'lietuvių', 'Lithuanian', 'sausis,vasaris,kovas,balandis,gegužė,birželis,liepa,rugpjūtis,rugsėjis,spalis,lapkritis,gruodis', 'sau,vas,kov,bal,geg,bir,lie,rgp,rgs,spl,lap,grd', 'pirmadienis,antradienis,trečiadienis,ketvirtadienis,penktadienis,šeštadienis,sekmadienis', 1063, 1063
UNION ALL SELECT 27, 'dmy', 7, 0, 'Português (Brasil)', 'Brazilian', 'Janeiro,Fevereiro,Março,Abril,Maio,Junho,Julho,Agosto,Setembro,Outubro,Novembro,Dezembro', 'Jan,Fev,Mar,Abr,Mai,Jun,Jul,Ago,Set,Out,Nov,Dez', 'Segunda-Feira,Terça-Feira,Quarta-Feira,Quinta-Feira,Sexta-Feira,Sábado,Domingo', 1046, 1046
UNION ALL SELECT 28, 'ymd', 7, 0, '繁體中文', 'Traditional Chinese', '一月,二月,三月,四月,五月,六月,七月,八月,九月,十月,十一月,十二月', '01,02,03,04,05,06,07,08,09,10,11,12', '星期一,星期二,星期三,星期四,星期五,星期六,星期日', 1028, 1028
UNION ALL SELECT 29, 'ymd', 7, 0, '한국어', 'Korean', '01,02,03,04,05,06,07,08,09,10,11,12', '01,02,03,04,05,06,07,08,09,10,11,12', '월요일,화요일,수요일,목요일,금요일,토요일,일요일', 1042, 1042
UNION ALL SELECT 30, 'ymd', 7, 0, '简体中文', 'Simplified Chinese', '01,02,03,04,05,06,07,08,09,10,11,12', '01,02,03,04,05,06,07,08,09,10,11,12', '星期一,星期二,星期三,星期四,星期五,星期六,星期日', 2052, 2052
UNION ALL SELECT 31, 'dmy', 1, 0, 'Arabic', 'Arabic', 'Muharram,Safar,Rabie I,Rabie II,Jumada I,Jumada II,Rajab,Shaaban,Ramadan,Shawwal,Thou Alqadah,Thou Alhajja', 'Jan,Feb,Mar,Apr,May,Jun,Jul,Aug,Sep,Oct,Nov,Dec', 'Monday,Tuesday,Wednesday,Thursday,Friday,Saturday,Sunday', 1025, 1025
UNION ALL SELECT 32, 'dmy', 7, 0, 'ไทย', 'Thai', 'มกราคม,กุมภาพันธ์,มีนาคม,เมษายน,พฤษภาคม,มิถุนายน,กรกฎาคม,สิงหาคม,กันยายน,ตุลาคม,พฤศจิกายน,ธันวาคม', 'ม.ค.,ก.พ.,มี.ค.,เม.ย.,พ.ค.,มิ.ย.,ก.ค.,ส.ค.,ก.ย.,ต.ค.,พ.ย.,ธ.ค.', 'จันทร์,อังคาร,พุธ,พฤหัสบดี,ศุกร์,เสาร์,อาทิตย์', 1054, 1054
UNION ALL SELECT 33, 'dmy', 1, 0, 'norsk (bokmål)', 'Bokmål', 'januar,februar,mars,april,mai,juni,juli,august,september,oktober,november,desember', 'jan,feb,mar,apr,mai,jun,jul,aug,sep,okt,nov,des', 'mandag,tirsdag,onsdag,torsdag,fredag,lørdag,søndag', 1044, 1044;

DROP VIEW IF EXISTS __view_info_schemata;
CREATE VIEW __view_info_schemata AS
SELECT tsql_db_name() AS CATALOG_NAME,
       name AS SCHEMA_NAME,
       CASE principal_id WHEN 1 THEN 'dbo' ELSE name END AS SCHEMA_OWNER,
       CAST(NULL AS TEXT) AS DEFAULT_CHARACTER_SET_CATALOG,
       CAST(NULL AS TEXT) AS DEFAULT_CHARACTER_SET_SCHEMA,
       'iso_1' AS DEFAULT_CHARACTER_SET_NAME
FROM __view_sys_schemas;

DROP VIEW IF EXISTS __view_info_tables;
CREATE VIEW __view_info_tables AS
SELECT
    tsql_db_name() AS TABLE_CATALOG,
    s.name AS TABLE_SCHEMA,
    t.name AS TABLE_NAME,
    'BASE TABLE' AS TABLE_TYPE
FROM __sys_tables t
JOIN __sys_schemas s ON s.schema_id = t.schema_id
WHERE t.is_user_table = 1 AND tsql_can_see_object(t.object_id) = 1
UNION ALL
SELECT
    tsql_db_name() AS TABLE_CATALOG,
    s.name AS TABLE_SCHEMA,
    m.name AS TABLE_NAME,
    'VIEW' AS TABLE_TYPE
FROM __sys_modules m
JOIN __sys_schemas s ON s.schema_id = m.schema_id
WHERE m.object_type = 'V' AND tsql_can_see_object(m.object_id) = 1;

DROP VIEW IF EXISTS __view_column_types;
CREATE VIEW __view_column_types AS
SELECT
    t.object_type AS object_type,
    tsql_db_name() AS TABLE_CATALOG,
    s.name AS TABLE_SCHEMA,
    t.name AS TABLE_NAME,
    c.name AS COLUMN_NAME,
    c.column_id AS ORDINAL_POSITION,
    CASE WHEN tsql_can_see_def(c.object_id) = 1 THEN c.default_definition ELSE NULL END AS COLUMN_DEFAULT,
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
        WHEN 240 THEN (SELECT tp.name FROM __sys_types tp WHERE tp.user_type_id = c.user_type_id)
        ELSE 'sql_variant'
    END AS DATA_TYPE,
    CASE
        WHEN c.system_type_id IN (167, 175, 165, 173) THEN c.max_length
        WHEN c.user_type_id = 128 THEN 892
        WHEN c.system_type_id IN (231, 239) THEN
            CASE WHEN c.max_length = -1 THEN -1 ELSE c.max_length / 2 END
        WHEN c.system_type_id IN (35, 34) THEN 2147483647
        WHEN c.system_type_id = 99 THEN 1073741823
        WHEN c.system_type_id IN (240, 241) THEN -1
        ELSE NULL
    END AS CHARACTER_MAXIMUM_LENGTH,
    CASE
        WHEN c.system_type_id IN (167, 175, 165, 173, 231, 239) THEN c.max_length
        WHEN c.system_type_id IN (35, 34) THEN 2147483647
        WHEN c.system_type_id = 99 THEN 2147483646
        WHEN c.system_type_id IN (240, 241) THEN -1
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
    CASE WHEN d.name IS NOT NULL THEN tsql_db_name() END AS DOMAIN_CATALOG,
    sd.name AS DOMAIN_SCHEMA,
    d.name AS DOMAIN_NAME
FROM __sys_columns c
JOIN (SELECT object_id, name, schema_id, 'U' AS object_type FROM __sys_tables
      UNION ALL SELECT object_id, name, schema_id, object_type FROM __sys_modules) t ON t.object_id = c.object_id
JOIN __sys_schemas s ON s.schema_id = t.schema_id
LEFT JOIN __sys_alias_types d ON d.user_type_id = c.user_type_id
LEFT JOIN __sys_schemas sd ON sd.schema_id = d.schema_id
WHERE tsql_can_see_object(c.object_id) = 1;

DROP VIEW IF EXISTS __view_info_columns;
CREATE VIEW __view_info_columns AS
SELECT TABLE_CATALOG, TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, ORDINAL_POSITION, COLUMN_DEFAULT, IS_NULLABLE, DATA_TYPE, CHARACTER_MAXIMUM_LENGTH, CHARACTER_OCTET_LENGTH, NUMERIC_PRECISION, NUMERIC_PRECISION_RADIX, NUMERIC_SCALE, DATETIME_PRECISION, CHARACTER_SET_CATALOG, CHARACTER_SET_SCHEMA, CHARACTER_SET_NAME, COLLATION_CATALOG, COLLATION_SCHEMA, COLLATION_NAME, DOMAIN_CATALOG, DOMAIN_SCHEMA, DOMAIN_NAME
FROM __view_column_types WHERE object_type IN ('U', 'V');

DROP VIEW IF EXISTS __view_sys_index_columns;
CREATE VIEW __view_sys_index_columns AS
SELECT *, 0 AS "column_store_order_ordinal"
FROM (
SELECT object_id, index_id, index_column_id, column_id, key_ordinal,
       COALESCE((SELECT i.partition_column = c.column_id FROM __sys_indexes i
                 WHERE i.object_id = c.object_id AND i.index_id = c.index_id), 0) AS partition_ordinal,
       is_descending_key, is_included_column
FROM __sys_index_columns c
UNION ALL
-- A clustered columnstore holds every column of its table.
SELECT i.object_id, i.index_id, ROW_NUMBER() OVER (PARTITION BY i.object_id ORDER BY c.column_id), c.column_id, 0,
       COALESCE(i.partition_column = c.column_id, 0), 0, 1
FROM __sys_indexes i JOIN __sys_columns c ON c.object_id = i.object_id AND c.is_computed = 0
WHERE i.kind = 5
UNION ALL
-- A partitioned index also holds the column of its partitions.
SELECT i.object_id, i.index_id,
       1 + (SELECT COUNT(*) FROM __sys_index_columns c WHERE c.object_id = i.object_id AND c.index_id = i.index_id),
       i.partition_column, 0, 1, 0, 0
FROM __sys_indexes i
WHERE i.partition_column IS NOT NULL AND i.kind IS NOT 5 AND NOT EXISTS (
    SELECT 1 FROM __sys_index_columns c
    WHERE c.object_id = i.object_id AND c.index_id = i.index_id AND c.column_id = i.partition_column
)
UNION ALL
SELECT t.object_id, 0, 1, t.partition_column, 0, 1, 0, 0
FROM __sys_tables t
WHERE t.partition_column IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM __sys_indexes i WHERE i.object_id = t.object_id AND i.index_id = 1)
);

DROP VIEW IF EXISTS __view_sys_foreign_key_columns;
CREATE VIEW __view_sys_foreign_key_columns AS
SELECT constraint_object_id, constraint_column_id, parent_object_id, parent_column_id,
       referenced_object_id, referenced_column_id
FROM __sys_fk_columns;

DROP VIEW IF EXISTS __view_sys_default_constraints;
CREATE VIEW __view_sys_default_constraints AS
SELECT
    COALESCE(c.default_constraint_name, 'DF_' || t.name || '_' || c.name) AS name,
    (1000000000 + c.object_id * 1000 + c.column_id) AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    t.schema_id AS schema_id,
    c.object_id AS parent_object_id,
    ('D ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'DEFAULT_CONSTRAINT' AS type_desc,
    t.create_date AS create_date,
    t.modify_date AS modify_date,
    0 AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published,
    c.column_id AS parent_column_id,
    CASE WHEN tsql_can_see_def(c.object_id) = 1 THEN c.default_definition ELSE NULL END AS definition,
    (c.default_constraint_name IS NULL OR EXISTS(SELECT 1 FROM __sys_generated_names g WHERE g.name=c.default_constraint_name AND g.parent_object_id=c.object_id)) AS is_system_named
FROM __sys_columns c
JOIN __sys_tables t ON t.object_id = c.object_id
WHERE c.is_computed = 0
  AND c.default_expr IS NOT NULL
  AND COALESCE(c.default_constraint_name, '') NOT LIKE '__pql_df_bind_%'
  AND tsql_can_see_object(c.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_procedures;
CREATE VIEW __view_sys_procedures AS
SELECT m.name AS name, m.object_id AS object_id, CAST(NULL AS INTEGER) AS principal_id,
       m.schema_id AS schema_id, 0 AS parent_object_id,
       ('P ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type, 'SQL_STORED_PROCEDURE' AS type_desc,
       m.create_date AS create_date, m.modify_date AS modify_date,
       0 AS is_ms_shipped, 0 AS is_published, 0 AS is_schema_published,
       0 AS is_auto_executed, 0 AS is_execution_replicated,
       0 AS is_repl_serializable_only, 0 AS skips_repl_constraints
FROM __sys_modules m WHERE m.object_type = 'P' AND tsql_can_see_object(m.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_views;
CREATE VIEW __view_sys_views AS
SELECT m.name AS name, m.object_id AS object_id, m.schema_id AS schema_id,
       0 AS parent_object_id, NULL AS principal_id,
       ('V ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type, 'VIEW' AS type_desc,
       m.create_date AS create_date, m.modify_date AS modify_date,
       0 AS is_ms_shipped, 0 AS is_published, 0 AS is_schema_published,
       0 AS is_replicated, 0 AS has_replication_filter,
       tsql_module_option(m.definition, 'VIEW_METADATA') AS has_opaque_metadata,
       0 AS has_unchecked_assembly_data,
       CASE WHEN UPPER(COALESCE(m.definition, '')) LIKE '%WITH CHECK OPTION%' THEN 1 ELSE 0 END AS with_check_option,
       0 AS is_date_correlation_view, 0 AS is_tracked_by_cdc, 0 AS has_snapshot,
       0 AS ledger_view_type, 'NON_LEDGER_VIEW' AS ledger_view_type_desc, 0 AS is_dropped_ledger_view
FROM __sys_modules m WHERE m.object_type = 'V' AND tsql_can_see_object(m.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_sequences;
CREATE VIEW __view_sys_sequences AS
SELECT
    s.name AS name,
    s.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    s.schema_id AS schema_id,
    0 AS parent_object_id,
    ('SO' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'SEQUENCE_OBJECT' AS type_desc,
    '2026-01-01 00:00:00' AS create_date,
    '2026-01-01 00:00:00' AS modify_date,
    0 AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published,
    tsql_variant_pack(s.spec, coalesce(s.start_value, s.current_value)) AS start_value,
    tsql_variant_pack(s.spec, s.increment_by) AS increment,
    tsql_variant_pack(s.spec, s.min_value) AS minimum_value,
    tsql_variant_pack(s.spec, s.max_value) AS maximum_value,
    s.is_cycling AS is_cycling,
    s.is_cached AS is_cached,
    s.cache_size AS cache_size,
    s.system_type_id AS system_type_id,
    COALESCE(s.user_type_id, s.system_type_id) AS user_type_id,
    s.precision AS precision,
    0 AS scale,
    tsql_variant_pack(s.spec, coalesce(tsql_sequence(n.name, s.name, 'current'), s.current_value)) AS current_value,
    coalesce(tsql_sequence(n.name, s.name, 'exhausted'), 0) AS is_exhausted,
    CASE WHEN tsql_sequence(n.name, s.name, 'last') IS NOT NULL THEN tsql_variant_pack(s.spec, tsql_sequence(n.name, s.name, 'last')) END AS last_used_value
FROM (SELECT *, CASE system_type_id WHEN 48 THEN 'TINYINT' WHEN 52 THEN 'SMALLINT' WHEN 56 THEN 'INT' WHEN 106 THEN 'DECIMAL(' || precision || ',0)' WHEN 108 THEN 'NUMERIC(' || precision || ',0)' ELSE 'BIGINT' END AS spec FROM __sys_sequences) s
JOIN __sys_schemas n ON n.schema_id = s.schema_id
WHERE tsql_can_see_object(s.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_sql_modules;
CREATE VIEW __view_sys_sql_modules AS
SELECT object_id,
       CASE WHEN tsql_can_see_def(object_id) = 1 THEN definition ELSE NULL END AS definition,
       1 AS uses_ansi_nulls,
       1 AS uses_quoted_identifier,
       tsql_module_option(definition, 'SCHEMABINDING') AS is_schema_bound,
       0 AS uses_database_collation,
       0 AS is_recompiled,
       (object_type = 'FN' AND tsql_module_option(definition, 'RETURNS')) AS null_on_null_input,
       execute_as AS execute_as_principal_id,
       0 AS uses_native_compilation,
       0 AS inline_type,
       0 AS is_inlineable
FROM __sys_modules
WHERE tsql_can_see_object(object_id) = 1;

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
    CASE WHEN tsql_can_see_def(m.object_id) = 1 THEN m.definition ELSE NULL END AS text
FROM __sys_modules m
WHERE tsql_can_see_object(m.object_id) = 1;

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
FROM __view_sys_shown_objects o;

DROP VIEW IF EXISTS __view_sys_database_principals;
CREATE VIEW __view_sys_database_principals AS
SELECT *, CAST(NULL AS TEXT) AS "tenant_id"
FROM (
SELECT name, principal_id, type, type_desc, default_schema_name, create_date,
       create_date AS modify_date,
       CAST(1 AS INTEGER) AS owning_principal_id,
       tsql_suser_sid(COALESCE(login_name, CASE WHEN lower(name) = 'dbo' THEN 'sa' ELSE name END)) AS sid,
       is_fixed_role,
       1 AS authentication_type, 'INSTANCE' AS authentication_type_desc,
       'us_english' AS default_language_name, 1033 AS default_language_lcid,
       0 AS allow_encrypted_value_modifications
FROM __sys_principals
WHERE tsql_can_see_principal(principal_id) = 1
);

DROP VIEW IF EXISTS __view_sys_database_role_members;
CREATE VIEW __view_sys_database_role_members AS
SELECT role_principal_id, member_principal_id FROM __sys_role_members;

DROP VIEW IF EXISTS __view_sys_database_permissions;
CREATE VIEW __view_sys_database_permissions AS
SELECT CASE class_desc WHEN 'DATABASE' THEN 0 WHEN 'OBJECT_OR_COLUMN' THEN 1 WHEN 'SCHEMA' THEN 3
                       WHEN 'DATABASE_PRINCIPAL' THEN 4 WHEN 'TYPE' THEN 6 ELSE 0 END AS class,
       class_desc, major_id, minor_id, grantee_principal_id,
       1 AS grantor_principal_id,
       SUBSTR(CASE permission_name
           WHEN 'SELECT' THEN 'SL' WHEN 'INSERT' THEN 'IN' WHEN 'UPDATE' THEN 'UP' WHEN 'DELETE' THEN 'DL'
           WHEN 'EXECUTE' THEN 'EX' WHEN 'REFERENCES' THEN 'RF' WHEN 'CONTROL' THEN 'CL' WHEN 'ALTER' THEN 'AL'
           WHEN 'CONNECT' THEN 'CO' WHEN 'IMPERSONATE' THEN 'IM' WHEN 'TAKE OWNERSHIP' THEN 'TO'
           WHEN 'VIEW DEFINITION' THEN 'VW' WHEN 'VIEW DATABASE STATE' THEN 'VWDS' WHEN 'SHOWPLAN' THEN 'SPLN'
           WHEN 'UNMASK' THEN 'UMSK' WHEN 'CREATE TABLE' THEN 'CRTB' WHEN 'CREATE VIEW' THEN 'CRVW'
           WHEN 'CREATE PROCEDURE' THEN 'CRPR' WHEN 'CREATE FUNCTION' THEN 'CRFN' WHEN 'CREATE SCHEMA' THEN 'CRSM'
           WHEN 'CREATE TYPE' THEN 'CRTY' WHEN 'CREATE ROLE' THEN 'CRRL' WHEN 'CREATE SYNONYM' THEN 'CRSN'
           ELSE permission_name END || '    ', 1, 4) AS type,
       permission_name, state,
       CASE state WHEN 'G' THEN 'GRANT' WHEN 'W' THEN 'GRANT_WITH_GRANT_OPTION' WHEN 'D' THEN 'DENY' ELSE 'REVOKE' END AS state_desc
FROM (SELECT class_desc, major_id, 0 AS minor_id, grantee_principal_id, permission_name, state FROM __sys_permissions
      UNION ALL
      SELECT 'OBJECT_OR_COLUMN', major_id, column_id, grantee_principal_id, permission_name, state FROM __sys_column_permissions);

DROP VIEW IF EXISTS __view_sys_security_policies;
CREATE VIEW __view_sys_security_policies AS
SELECT *, CAST(NULL AS INTEGER) AS "principal_id", 0 AS "parent_object_id", CAST(NULL AS TEXT) AS "type", CAST(NULL AS TEXT) AS "type_desc", '1900-01-01 00:00:00.000' AS "create_date", '1900-01-01 00:00:00.000' AS "modify_date", 0 AS "is_ms_shipped", 0 AS "is_not_for_replication", CAST(NULL AS INTEGER) AS "uses_database_collation", 0 AS "is_schema_bound"
FROM (
SELECT name, object_id, schema_id, is_enabled FROM __sys_security_policies
);

DROP VIEW IF EXISTS __view_sys_security_predicates;
CREATE VIEW __view_sys_security_predicates AS
SELECT *, CAST(NULL AS INTEGER) AS "operation", CAST(NULL AS TEXT) AS "operation_desc"
FROM (
SELECT object_id, 1 AS security_predicate_id, target_object_id,
       predicate_func AS predicate_definition, 0 AS predicate_type,
       'FILTER' AS predicate_type_desc
FROM __sys_security_policies
);

DROP VIEW IF EXISTS __view_sys_masked_columns;
CREATE VIEW __view_sys_masked_columns AS
SELECT vc.object_id, vc.name, vc.column_id, vc.system_type_id, vc.user_type_id, vc.max_length, vc.precision, vc.scale,
       vc.collation_name, vc.is_nullable, vc.is_ansi_padded, vc.is_rowguidcol, vc.is_identity, vc.is_filestream,
       vc.is_replicated, vc.is_non_sql_subscribed, vc.is_merge_published, vc.is_dts_replicated, vc.is_xml_document,
       vc.xml_collection_id, vc.default_object_id, vc.rule_object_id,
       CAST(NULL AS TEXT) AS definition, 1 AS uses_database_collation, 0 AS is_persisted,
       vc.is_computed, vc.is_sparse, vc.is_column_set, vc.generated_always_type, vc.generated_always_type_desc,
       vc.encryption_type, vc.encryption_type_desc, vc.encryption_algorithm_name, vc.column_encryption_key_id,
       vc.column_encryption_key_database_name, vc.is_hidden, vc.is_masked, c.masking_function,
       vc.graph_type, vc.graph_type_desc, vc.is_data_deletion_filter_column, vc.ledger_view_column_type,
       vc.ledger_view_column_type_desc, vc.is_dropped_ledger_column
FROM __view_sys_columns vc
JOIN __sys_columns c ON c.object_id = vc.object_id AND c.column_id = vc.column_id
WHERE c.masking_function IS NOT NULL AND tsql_can_see_object(vc.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_configurations;
CREATE VIEW __view_sys_configurations AS
SELECT 101 AS configuration_id, 'recovery interval (min)' AS name,
       tsql_variant_pack('INT', 0) AS value,
       tsql_variant_pack('INT', 0) AS minimum,
       tsql_variant_pack('INT', 32767) AS maximum,
       tsql_variant_pack('INT', 0) AS value_in_use,
       'Maximum recovery interval in minutes' AS description,
       1 AS is_dynamic, 1 AS is_advanced
UNION ALL
SELECT 1543, 'max server memory (MB)',
       tsql_variant_pack('INT', 2147483647),
       tsql_variant_pack('INT', 128),
       tsql_variant_pack('INT', 2147483647),
       tsql_variant_pack('INT', 2147483647),
       'Maximum size of server memory (MB)',
       1, 1;

DROP VIEW IF EXISTS __view_sys_filegroups;
CREATE VIEW __view_sys_filegroups AS
SELECT *, CAST(NULL AS INTEGER) AS "is_system", CAST(NULL AS TEXT) AS "filegroup_guid", CAST(NULL AS INTEGER) AS "log_filegroup_id", CAST(NULL AS INTEGER) AS "is_read_only", CAST(NULL AS INTEGER) AS "is_autogrow_all_files"
FROM (
SELECT 'PRIMARY' AS name, 1 AS data_space_id, 'FG' AS type, 'ROWS_FILEGROUP' AS type_desc, 1 AS is_default
UNION ALL
SELECT fg_name, 1 + ROW_NUMBER() OVER (ORDER BY LOWER(fg_name)) AS data_space_id, 'FG' AS type, 'ROWS_FILEGROUP' AS type_desc, 0 AS is_default
FROM (SELECT MIN(fg_name) AS fg_name FROM (
        SELECT filegroup AS fg_name FROM __sys_tables WHERE LOWER(filegroup) != 'primary'
        UNION ALL SELECT value FROM json_each(tsql_filegroups()))
    GROUP BY LOWER(fg_name))
);

DROP VIEW IF EXISTS __view_sys_sql_logins;
CREATE VIEW __view_sys_sql_logins AS
SELECT 'sa' AS name, 1 AS principal_id, CAST(X'01' AS BLOB) AS sid,
       'S' AS type, 'SQL_LOGIN' AS type_desc, 0 AS is_disabled,
       '2026-01-01 00:00:00' AS create_date, '2026-01-01 00:00:00' AS modify_date,
       'master' AS default_database_name, 'us_english' AS default_language_name,
       CAST(NULL AS INTEGER) AS credential_id, 0 AS is_policy_checked,
       0 AS is_expiration_checked, CAST(NULL AS BLOB) AS password_hash;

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
WHERE (i.is_primary_key = 1 OR i.is_unique_constraint = 1) AND tsql_can_see_object(t.object_id) = 1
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
JOIN __sys_schemas s ON s.schema_id = t.schema_id
WHERE tsql_can_see_object(t.object_id) = 1
UNION ALL
SELECT tsql_db_name(), s.name, k.name, tsql_db_name(), s.name, t.name, 'CHECK', 'NO', 'NO'
FROM __sys_check_constraints k
JOIN __sys_tables t ON t.object_id = k.parent_object_id
JOIN __sys_schemas s ON s.schema_id = t.schema_id
WHERE tsql_can_see_object(t.object_id) = 1;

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
WHERE (i.is_primary_key = 1 OR i.is_unique_constraint = 1) AND tsql_can_see_object(t.object_id) = 1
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
JOIN __sys_columns c ON c.object_id = fc.parent_object_id AND c.column_id = fc.parent_column_id
WHERE tsql_can_see_object(t.object_id) = 1;

DROP VIEW IF EXISTS __view_info_constraint_column_usage;
CREATE VIEW __view_info_constraint_column_usage AS
SELECT TABLE_CATALOG, TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME,
       CONSTRAINT_CATALOG, CONSTRAINT_SCHEMA, CONSTRAINT_NAME
FROM __view_info_key_column_usage
UNION ALL
SELECT tsql_db_name(), s.name, t.name, c.name, tsql_db_name(), s.name, k.name
FROM __sys_check_constraints k
JOIN __sys_tables t ON t.object_id = k.parent_object_id
JOIN __sys_schemas s ON s.schema_id = t.schema_id
JOIN __sys_columns c ON c.object_id = t.object_id
    AND instr(LOWER(k.tsql_definition), '[' || LOWER(REPLACE(c.name, ']', ']]')) || ']') > 0
WHERE tsql_can_see_object(t.object_id) = 1;

DROP VIEW IF EXISTS __view_routine_types;
CREATE VIEW __view_routine_types AS
SELECT p.object_id, p.parameter_id, p.name, p.is_output,
    COALESCE((SELECT st.name FROM __sys_alias_types d JOIN __sys_schemas st ON st.schema_id = d.schema_id WHERE d.user_type_id = p.user_type_id),
        (SELECT st.name FROM __sys_table_types d JOIN __sys_schemas st ON st.schema_id = d.schema_id WHERE d.type_table_object_id = p.user_type_id)) AS type_schema,
    COALESCE((SELECT d.name FROM __sys_alias_types d WHERE d.user_type_id = p.user_type_id),
        (SELECT d.name FROM __sys_table_types d WHERE d.type_table_object_id = p.user_type_id)) AS type_name,
    CASE p.system_type_id WHEN 243 THEN 'table type' ELSE COALESCE(tp.name, 'sql_variant') END AS data_type,
    CASE
        WHEN p.system_type_id IN (167, 175, 165, 173) THEN p.max_length
        WHEN p.system_type_id IN (231, 239) THEN CASE WHEN p.max_length = -1 THEN -1 ELSE p.max_length / 2 END
        WHEN p.system_type_id IN (35, 34) THEN 2147483647
        WHEN p.system_type_id = 99 THEN 1073741823
        WHEN p.system_type_id = 241 THEN -1
        WHEN p.system_type_id = 98 THEN 0
    END AS character_length,
    CASE
        WHEN p.system_type_id IN (167, 175, 165, 173, 231, 239) THEN p.max_length
        WHEN p.system_type_id IN (35, 34) THEN 2147483647
        WHEN p.system_type_id = 99 THEN 2147483646
        WHEN p.system_type_id = 241 THEN -1
        WHEN p.system_type_id = 98 THEN 0
    END AS octet_length,
    CASE WHEN p.system_type_id IN (35, 99, 167, 175, 231, 239)
        THEN (SELECT collation_name FROM __sys_databases_cache WHERE name = tsql_db_name()) END AS collation_name,
    CASE WHEN p.system_type_id IN (231, 239, 99) THEN 'UNICODE' WHEN p.system_type_id IN (167, 175, 35) THEN 'iso_1' END AS character_set,
    CASE p.system_type_id WHEN 106 THEN p.precision WHEN 108 THEN p.precision WHEN 48 THEN 3 WHEN 52 THEN 5 WHEN 56 THEN 10
        WHEN 127 THEN 19 WHEN 60 THEN 19 WHEN 122 THEN 10 WHEN 62 THEN 53 WHEN 59 THEN 24 END AS numeric_precision,
    CASE WHEN p.system_type_id IN (48, 52, 56, 127, 106, 108, 60, 122) THEN 10
        WHEN p.system_type_id IN (59, 62) THEN 2 END AS numeric_radix,
    CASE WHEN p.system_type_id IN (106, 108) THEN p.scale WHEN p.system_type_id IN (48, 52, 56, 127) THEN 0
        WHEN p.system_type_id IN (60, 122) THEN 4 END AS numeric_scale,
    CASE WHEN p.system_type_id IN (41, 42, 43) THEN p.scale WHEN p.system_type_id = 61 THEN 3
        WHEN p.system_type_id IN (40, 58) THEN 0 END AS datetime_precision
FROM __sys_parameters p
LEFT JOIN __sys_types tp ON tp.system_type_id = p.system_type_id AND tp.user_type_id = p.system_type_id;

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
    CAST(NULL AS TEXT) AS MODULE_CATALOG,
    CAST(NULL AS TEXT) AS MODULE_SCHEMA,
    CAST(NULL AS TEXT) AS MODULE_NAME,
    CAST(NULL AS TEXT) AS UDT_CATALOG,
    CAST(NULL AS TEXT) AS UDT_SCHEMA,
    CAST(NULL AS TEXT) AS UDT_NAME,
    CASE WHEN m.object_type IN ('IF', 'TF') THEN 'TABLE' ELSE r.data_type END AS DATA_TYPE,
    r.character_length AS CHARACTER_MAXIMUM_LENGTH,
    r.octet_length AS CHARACTER_OCTET_LENGTH,
    CAST(NULL AS TEXT) AS COLLATION_CATALOG,
    CAST(NULL AS TEXT) AS COLLATION_SCHEMA,
    r.collation_name AS COLLATION_NAME,
    CAST(NULL AS TEXT) AS CHARACTER_SET_CATALOG,
    CAST(NULL AS TEXT) AS CHARACTER_SET_SCHEMA,
    r.character_set AS CHARACTER_SET_NAME,
    r.numeric_precision AS NUMERIC_PRECISION,
    r.numeric_radix AS NUMERIC_PRECISION_RADIX,
    r.numeric_scale AS NUMERIC_SCALE,
    r.datetime_precision AS DATETIME_PRECISION,
    CAST(NULL AS TEXT) AS INTERVAL_TYPE,
    CAST(NULL AS INTEGER) AS INTERVAL_PRECISION,
    CAST(NULL AS TEXT) AS TYPE_UDT_CATALOG,
    CAST(NULL AS TEXT) AS TYPE_UDT_SCHEMA,
    CAST(NULL AS TEXT) AS TYPE_UDT_NAME,
    CAST(NULL AS TEXT) AS SCOPE_CATALOG,
    CAST(NULL AS TEXT) AS SCOPE_SCHEMA,
    CAST(NULL AS TEXT) AS SCOPE_NAME,
    CAST(NULL AS INTEGER) AS MAXIMUM_CARDINALITY,
    CAST(NULL AS TEXT) AS DTD_IDENTIFIER,
    'SQL' AS ROUTINE_BODY,
    CASE WHEN tsql_can_see_def(m.object_id) = 1 THEN SUBSTR(m.definition, 1, 4000) ELSE NULL END AS ROUTINE_DEFINITION,
    CAST(NULL AS TEXT) AS EXTERNAL_NAME,
    CAST(NULL AS TEXT) AS EXTERNAL_LANGUAGE,
    CAST(NULL AS TEXT) AS PARAMETER_STYLE,
    'NO' AS IS_DETERMINISTIC,
    CASE WHEN m.object_type = 'P' THEN 'MODIFIES' ELSE 'READS' END AS SQL_DATA_ACCESS,
    CASE WHEN m.object_type <> 'P' THEN 'NO' END AS IS_NULL_CALL,
    CAST(NULL AS TEXT) AS SQL_PATH,
    'YES' AS SCHEMA_LEVEL_ROUTINE,
    CASE WHEN m.object_type = 'P' THEN -1 ELSE 0 END AS MAX_DYNAMIC_RESULT_SETS,
    'NO' AS IS_USER_DEFINED_CAST,
    'NO' AS IS_IMPLICITLY_INVOCABLE,
    m.create_date AS CREATED,
    m.modify_date AS LAST_ALTERED
FROM __sys_modules m
JOIN __sys_schemas s ON s.schema_id = m.schema_id
LEFT JOIN __view_routine_types r ON m.object_type = 'FN' AND r.object_id = m.object_id AND r.parameter_id = 0
WHERE m.object_type IN ('P', 'FN', 'IF', 'TF') AND tsql_can_see_object(m.object_id) = 1;

DROP VIEW IF EXISTS __view_info_views;
CREATE VIEW __view_info_views AS
SELECT
    tsql_db_name() AS TABLE_CATALOG,
    s.name AS TABLE_SCHEMA,
    m.name AS TABLE_NAME,
    CASE WHEN tsql_can_see_def(m.object_id) = 1 THEN SUBSTR(m.definition, 1, 4000) ELSE NULL END AS VIEW_DEFINITION,
    'NONE' AS CHECK_OPTION,
    'NO' AS IS_UPDATABLE
FROM __sys_modules m
JOIN __sys_schemas s ON s.schema_id = m.schema_id
WHERE m.object_type = 'V' AND tsql_can_see_object(m.object_id) = 1;

DROP VIEW IF EXISTS __view_info_referential_constraints;
CREATE VIEW __view_info_referential_constraints AS
SELECT
    tsql_db_name() AS CONSTRAINT_CATALOG,
    sp.name AS CONSTRAINT_SCHEMA,
    f.name AS CONSTRAINT_NAME,
    tsql_db_name() AS UNIQUE_CONSTRAINT_CATALOG,
    sr.name AS UNIQUE_CONSTRAINT_SCHEMA,
    ri.name AS UNIQUE_CONSTRAINT_NAME,
    'SIMPLE' AS MATCH_OPTION,
    CASE f.update_referential_action WHEN 1 THEN 'CASCADE' WHEN 2 THEN 'SET NULL' WHEN 3 THEN 'SET DEFAULT' ELSE 'NO ACTION' END AS UPDATE_RULE,
    CASE f.delete_referential_action WHEN 1 THEN 'CASCADE' WHEN 2 THEN 'SET NULL' WHEN 3 THEN 'SET DEFAULT' ELSE 'NO ACTION' END AS DELETE_RULE
FROM __sys_fks f
JOIN __sys_tables tp ON tp.object_id = f.parent_object_id
JOIN __sys_schemas sp ON sp.schema_id = tp.schema_id
JOIN __sys_tables tr ON tr.object_id = f.referenced_object_id
JOIN __sys_schemas sr ON sr.schema_id = tr.schema_id
LEFT JOIN __sys_indexes ri ON ri.object_id = tr.object_id AND ri.index_id = f.key_index_id
WHERE tsql_can_see_object(f.parent_object_id) = 1;

DROP VIEW IF EXISTS __view_info_check_constraints;
CREATE VIEW __view_info_check_constraints AS
SELECT
    tsql_db_name() AS CONSTRAINT_CATALOG,
    s.name AS CONSTRAINT_SCHEMA,
    cc.name AS CONSTRAINT_NAME,
    CASE WHEN tsql_can_see_def(cc.parent_object_id) = 1 THEN COALESCE(cc.tsql_definition, cc.definition) ELSE NULL END AS CHECK_CLAUSE
FROM __sys_check_constraints cc
JOIN __sys_tables t ON t.object_id = cc.parent_object_id
JOIN __sys_schemas s ON s.schema_id = t.schema_id
WHERE tsql_can_see_object(cc.parent_object_id) = 1;

DROP VIEW IF EXISTS __view_info_parameters;
CREATE VIEW __view_info_parameters AS
SELECT
    tsql_db_name() AS SPECIFIC_CATALOG,
    s.name AS SPECIFIC_SCHEMA,
    m.name AS SPECIFIC_NAME,
    r.parameter_id AS ORDINAL_POSITION,
    CASE WHEN r.parameter_id = 0 THEN 'OUT' WHEN r.is_output = 1 THEN 'INOUT' ELSE 'IN' END AS PARAMETER_MODE,
    CASE WHEN r.parameter_id = 0 THEN 'YES' ELSE 'NO' END AS IS_RESULT,
    'NO' AS AS_LOCATOR,
    r.name AS PARAMETER_NAME,
    r.data_type AS DATA_TYPE,
    r.character_length AS CHARACTER_MAXIMUM_LENGTH,
    r.octet_length AS CHARACTER_OCTET_LENGTH,
    CAST(NULL AS TEXT) AS COLLATION_CATALOG,
    CAST(NULL AS TEXT) AS COLLATION_SCHEMA,
    r.collation_name AS COLLATION_NAME,
    CAST(NULL AS TEXT) AS CHARACTER_SET_CATALOG,
    CAST(NULL AS TEXT) AS CHARACTER_SET_SCHEMA,
    r.character_set AS CHARACTER_SET_NAME,
    r.numeric_precision AS NUMERIC_PRECISION,
    r.numeric_radix AS NUMERIC_PRECISION_RADIX,
    r.numeric_scale AS NUMERIC_SCALE,
    r.datetime_precision AS DATETIME_PRECISION,
    CAST(NULL AS TEXT) AS INTERVAL_TYPE,
    CAST(NULL AS INTEGER) AS INTERVAL_PRECISION,
    CASE WHEN r.type_schema IS NOT NULL THEN tsql_db_name() END AS USER_DEFINED_TYPE_CATALOG,
    r.type_schema AS USER_DEFINED_TYPE_SCHEMA,
    r.type_name AS USER_DEFINED_TYPE_NAME,
    CAST(NULL AS TEXT) AS SCOPE_CATALOG,
    CAST(NULL AS TEXT) AS SCOPE_SCHEMA,
    CAST(NULL AS TEXT) AS SCOPE_NAME
FROM __view_routine_types r
JOIN __sys_modules m ON m.object_id = r.object_id
JOIN __sys_schemas s ON s.schema_id = m.schema_id
WHERE tsql_can_see_object(m.object_id) = 1;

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
WHERE tsql_can_see_type(at.user_type_id, at.schema_id, 1) = 1
UNION ALL
SELECT
    tsql_db_name() AS DOMAIN_CATALOG,
    s.name AS DOMAIN_SCHEMA,
    tt.name AS DOMAIN_NAME,
    'table type' AS DATA_TYPE,
    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL
FROM __sys_table_types tt
JOIN __sys_schemas s ON s.schema_id = tt.schema_id
WHERE tsql_can_see_type(tt.type_table_object_id, tt.schema_id, 1) = 1;

DROP VIEW IF EXISTS __view_sys_key_constraints;
CREATE VIEW __view_sys_key_constraints AS
SELECT *, CAST(NULL AS INTEGER) AS "is_enforced"
FROM (
SELECT
    i.name AS name,
    (500000000 + i.object_id * 100 + i.index_id) AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    t.schema_id AS schema_id,
    i.object_id AS parent_object_id,
    (CASE WHEN i.is_primary_key = 1 THEN 'PK' ELSE 'UQ' END) AS type,
    CASE WHEN i.is_primary_key = 1 THEN 'PRIMARY_KEY_CONSTRAINT' ELSE 'UNIQUE_CONSTRAINT' END AS type_desc,
    t.create_date AS create_date,
    t.modify_date AS modify_date,
    0 AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published,
    i.index_id AS unique_index_id,
    EXISTS(SELECT 1 FROM __sys_generated_names g WHERE g.name=i.name AND g.parent_object_id=i.object_id) AS is_system_named
FROM __sys_indexes i
JOIN __sys_tables t ON t.object_id = i.object_id
WHERE (i.is_primary_key = 1 OR i.is_unique_constraint = 1) AND tsql_can_see_object(i.object_id) = 1
);

DROP VIEW IF EXISTS __view_sys_check_constraints;
CREATE VIEW __view_sys_check_constraints AS
SELECT
    cc.name AS name,
    cc.object_id AS object_id,
    CAST(NULL AS INTEGER) AS principal_id,
    t.schema_id AS schema_id,
    cc.parent_object_id AS parent_object_id,
    ('C ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
    'CHECK_CONSTRAINT' AS type_desc,
    t.create_date AS create_date,
    t.modify_date AS modify_date,
    0 AS is_ms_shipped,
    0 AS is_published,
    0 AS is_schema_published,
    cc.is_disabled AS is_disabled,
    0 AS is_not_for_replication,
    cc.is_not_trusted AS is_not_trusted,
    cc.parent_column_id AS parent_column_id,
    CASE WHEN tsql_can_see_def(cc.parent_object_id) = 1 THEN COALESCE(cc.tsql_definition, cc.definition) ELSE NULL END AS definition,
    1 AS uses_database_collation,
    EXISTS(SELECT 1 FROM __sys_generated_names g WHERE g.name=cc.name AND g.parent_object_id=cc.parent_object_id) AS is_system_named
FROM __sys_check_constraints cc
JOIN __sys_tables t ON t.object_id = cc.parent_object_id
WHERE cc.name NOT LIKE '__pql_rl_bind_%' AND tsql_can_see_object(cc.parent_object_id) = 1;

DROP VIEW IF EXISTS __view_sys_partition_functions;
CREATE VIEW __view_sys_partition_functions AS
SELECT *, 0 AS "is_system", '1900-01-01 00:00:00.000' AS "create_date", '1900-01-01 00:00:00.000' AS "modify_date"
FROM (
SELECT name, function_id, 'R' AS type, 'RANGE' AS type_desc, fanout, boundary_value_on_right
FROM __sys_partition_functions
);

DROP VIEW IF EXISTS __view_sys_partition_range_values;
CREATE VIEW __view_sys_partition_range_values AS
SELECT v.function_id, v.boundary_id, 1 AS parameter_id,
       tsql_variant_pack(COALESCE(f.type_spec, f.type_name), v.value_text) AS value
FROM __sys_partition_range_values v
JOIN __sys_partition_functions f ON f.function_id = v.function_id;

DROP VIEW IF EXISTS __view_sys_partition_schemes;
CREATE VIEW __view_sys_partition_schemes AS
SELECT *, CAST(NULL AS INTEGER) AS "is_default", CAST(NULL AS INTEGER) AS "is_system"
FROM (
SELECT name, data_space_id + 65600 AS data_space_id, 'PS' AS type, 'PARTITION_SCHEME' AS type_desc, function_id
FROM __sys_partition_schemes
);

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
    m.create_date AS create_date,
    m.modify_date AS modify_date,
    0 AS is_ms_shipped,
    tr.is_disabled AS is_disabled,
    0 AS is_not_for_replication,
    tr.is_instead_of AS is_instead_of_trigger
FROM __sys_triggers tr
JOIN __sys_modules m ON m.object_id = tr.object_id
WHERE tsql_can_see_object(m.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_trigger_events;
CREATE VIEW __view_sys_trigger_events AS
SELECT tr.object_id AS object_id, 1 AS type, 'INSERT' AS type_desc,
       0 AS is_first, 0 AS is_last, CAST(NULL AS INTEGER) AS event_group_type,
       CAST(NULL AS TEXT) AS event_group_type_desc, 1 AS is_trigger_event
FROM __sys_triggers tr WHERE tr.on_insert = 1
UNION ALL
SELECT tr.object_id AS object_id, 2 AS type, 'UPDATE' AS type_desc,
       0 AS is_first, 0 AS is_last, CAST(NULL AS INTEGER) AS event_group_type,
       CAST(NULL AS TEXT) AS event_group_type_desc, 1 AS is_trigger_event
FROM __sys_triggers tr WHERE tr.on_update = 1
UNION ALL
SELECT tr.object_id AS object_id, 3 AS type, 'DELETE' AS type_desc,
       0 AS is_first, 0 AS is_last, CAST(NULL AS INTEGER) AS event_group_type,
       CAST(NULL AS TEXT) AS event_group_type_desc, 1 AS is_trigger_event
FROM __sys_triggers tr WHERE tr.on_delete = 1;

DROP VIEW IF EXISTS __view_sys_parameters;
CREATE VIEW __view_sys_parameters AS
SELECT object_id, name, parameter_id, system_type_id, COALESCE(user_type_id, system_type_id) AS user_type_id,
       max_length, precision, scale, is_output, 0 AS is_cursor_ref,
       0 AS has_default_value, 0 AS is_xml_document, NULL AS default_value,
       0 AS xml_collection_id, is_readonly, 1 AS is_nullable,
       NULL AS encryption_type, NULL AS encryption_type_desc,
       NULL AS encryption_algorithm_name, NULL AS column_encryption_key_id,
       NULL AS column_encryption_key_database_name
FROM __sys_parameters
WHERE tsql_can_see_object(object_id) = 1;

DROP VIEW IF EXISTS __view_sys_identity_columns;
CREATE VIEW __view_sys_identity_columns AS
SELECT *, CAST(NULL AS INTEGER) AS "graph_type", CAST(NULL AS TEXT) AS "graph_type_desc", CAST(NULL AS INTEGER) AS "is_data_deletion_filter_column", CAST(NULL AS INTEGER) AS "ledger_view_column_type", CAST(NULL AS TEXT) AS "ledger_view_column_type_desc", CAST(NULL AS INTEGER) AS "is_dropped_ledger_column"
FROM (
SELECT c.object_id AS object_id, c.name AS name, c.column_id AS column_id,
       c.system_type_id AS system_type_id, COALESCE(c.user_type_id, c.system_type_id) AS user_type_id,
       c.max_length AS max_length, c.precision AS precision, c.scale AS scale,
       c.collation_name AS collation_name, c.is_nullable AS is_nullable,
       c.system_type_id IN (98, 165, 167, 173, 175, 231, 239) AS is_ansi_padded, 0 AS is_rowguidcol, c.is_identity AS is_identity,
       c.is_computed AS is_computed, 0 AS is_filestream, 0 AS is_replicated,
       0 AS is_non_sql_subscribed, 0 AS is_merge_published, 0 AS is_dts_replicated,
       0 AS is_xml_document, 0 AS xml_collection_id, 0 AS default_object_id,
       0 AS rule_object_id, 0 AS is_sparse, 0 AS is_column_set,
       0 AS generated_always_type, 'NOT_APPLICABLE' AS generated_always_type_desc,
       c.encryption_type AS encryption_type, c.encryption_type_desc AS encryption_type_desc,
       c.encryption_algorithm_name AS encryption_algorithm_name,
       c.column_encryption_key_id AS column_encryption_key_id,
       CAST(NULL AS TEXT) AS column_encryption_key_database_name,
       0 AS is_hidden, CASE WHEN c.masking_function IS NOT NULL THEN 1 ELSE 0 END AS is_masked,
       tsql_variant_pack(
           CASE c.system_type_id WHEN 48 THEN 'TINYINT' WHEN 52 THEN 'SMALLINT' WHEN 56 THEN 'INT'
               WHEN 106 THEN 'DECIMAL(' || c.precision || ',0)' WHEN 108 THEN 'NUMERIC(' || c.precision || ',0)' ELSE 'BIGINT' END,
           c.identity_seed) AS seed_value,
       tsql_variant_pack(
           CASE c.system_type_id WHEN 48 THEN 'TINYINT' WHEN 52 THEN 'SMALLINT' WHEN 56 THEN 'INT'
               WHEN 106 THEN 'DECIMAL(' || c.precision || ',0)' WHEN 108 THEN 'NUMERIC(' || c.precision || ',0)' ELSE 'BIGINT' END,
           c.identity_increment) AS increment_value,
       CASE WHEN NULLIF(CASE WHEN i.identity_oid IS NOT NULL THEN i.last_value ELSE
          (SELECT sq.seq FROM sqlite_sequence sq JOIN __sys_tables t ON t.physical_name = sq.name WHERE t.object_id = c.object_id) END,
          (SELECT st.seq FROM sqlite_sequence st WHERE st.name = '#start' || c.object_id)) IS NOT NULL
       THEN tsql_variant_pack(
           CASE c.system_type_id WHEN 48 THEN 'TINYINT' WHEN 52 THEN 'SMALLINT' WHEN 56 THEN 'INT'
               WHEN 106 THEN 'DECIMAL(' || c.precision || ',0)' WHEN 108 THEN 'NUMERIC(' || c.precision || ',0)' ELSE 'BIGINT' END,
           NULLIF(CASE WHEN i.identity_oid IS NOT NULL THEN i.last_value ELSE
              (SELECT sq.seq FROM sqlite_sequence sq JOIN __sys_tables t ON t.physical_name = sq.name WHERE t.object_id = c.object_id) END,
              (SELECT st.seq FROM sqlite_sequence st WHERE st.name = '#start' || c.object_id))) END AS last_value,
       0 AS is_not_for_replication
FROM __sys_columns c LEFT JOIN (SELECT object_id AS identity_oid,last_value FROM __sys_identity_state) i ON i.identity_oid=c.object_id
WHERE c.is_identity = 1 AND tsql_can_see_object(c.object_id) = 1
);

DROP VIEW IF EXISTS __view_sys_computed_columns;
CREATE VIEW __view_sys_computed_columns AS
SELECT *, CAST(NULL AS INTEGER) AS "is_data_deletion_filter_column", CAST(NULL AS INTEGER) AS "ledger_view_column_type", CAST(NULL AS TEXT) AS "ledger_view_column_type_desc", CAST(NULL AS INTEGER) AS "is_dropped_ledger_column"
FROM (
SELECT c.object_id AS object_id, c.name AS name, c.column_id AS column_id,
       c.system_type_id AS system_type_id, COALESCE(c.user_type_id, c.system_type_id) AS user_type_id,
       c.max_length AS max_length, c.precision AS precision, c.scale AS scale,
       c.collation_name AS collation_name, c.is_nullable AS is_nullable,
       c.system_type_id IN (98, 165, 167, 173, 175, 231, 239) AS is_ansi_padded, 0 AS is_rowguidcol, c.is_identity AS is_identity,
       c.is_computed AS is_computed, 0 AS is_filestream, 0 AS is_replicated,
       0 AS is_non_sql_subscribed, 0 AS is_merge_published, 0 AS is_dts_replicated,
       0 AS is_xml_document, 0 AS xml_collection_id, 0 AS default_object_id,
       0 AS rule_object_id, 0 AS is_sparse, 0 AS is_column_set,
       0 AS generated_always_type, 'NOT_APPLICABLE' AS generated_always_type_desc,
       c.encryption_type AS encryption_type, c.encryption_type_desc AS encryption_type_desc,
       c.encryption_algorithm_name AS encryption_algorithm_name,
       c.column_encryption_key_id AS column_encryption_key_id,
       CAST(NULL AS TEXT) AS column_encryption_key_database_name,
       0 AS is_hidden, CASE WHEN c.masking_function IS NOT NULL THEN 1 ELSE 0 END AS is_masked,
       CAST(NULL AS INTEGER) AS graph_type, CAST(NULL AS TEXT) AS graph_type_desc,
       c.computed_definition AS definition, 1 AS uses_database_collation,
       (SELECT x.hidden = 3 FROM pragma_table_xinfo(t.physical_name) AS x
        WHERE x.name = c.name COLLATE NOCASE) AS is_persisted
FROM __sys_columns c JOIN __sys_tables t ON t.object_id=c.object_id
WHERE c.is_computed = 1
);

DROP VIEW IF EXISTS __view_sys_table_types;
CREATE VIEW __view_sys_table_types AS
SELECT name, 243 AS system_type_id, type_table_object_id AS user_type_id,
       schema_id, CAST(NULL AS INTEGER) AS principal_id,
       -1 AS max_length, 0 AS precision, 0 AS scale,
       CAST(NULL AS TEXT) AS collation_name, 0 AS is_nullable,
       1 AS is_user_defined, 0 AS is_assembly_type,
       0 AS default_object_id, 0 AS rule_object_id,
       1 AS is_table_type, type_table_object_id, 0 AS is_memory_optimized
FROM __sys_table_types;

DROP VIEW IF EXISTS __view_sys_synonyms;
CREATE VIEW __view_sys_synonyms AS
SELECT name, object_id, CAST(NULL AS INTEGER) AS principal_id,
       schema_id, 0 AS parent_object_id,
       ('SN' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type, 'SYNONYM' AS type_desc,
       create_date, modify_date, 0 AS is_ms_shipped, 0 AS is_published, 0 AS is_schema_published,
       base_object_name
FROM __sys_synonyms
WHERE tsql_can_see_object(object_id) = 1;

DROP VIEW IF EXISTS __view_sys_extended_properties;
CREATE VIEW __view_sys_extended_properties AS
SELECT class, CASE class WHEN 0 THEN 'DATABASE' WHEN 1 THEN 'OBJECT_OR_COLUMN' WHEN 2 THEN 'PARAMETER' WHEN 3 THEN 'SCHEMA'
           WHEN 4 THEN 'DATABASE_PRINCIPAL' WHEN 6 THEN 'TYPE' WHEN 7 THEN 'INDEX' ELSE 'DATASPACE' END AS class_desc,
       major_id, minor_id, name,
       CASE WHEN value IS NULL OR value LIKE '{"t":%' THEN value ELSE json_object('t', 'NVARCHAR(4000)', 'v', value) END AS value
FROM __sys_extended_properties p
WHERE EXISTS (SELECT 1 FROM __pql_property_targets t WHERE t.class = p.class AND t.major_id = p.major_id AND t.minor_id = p.minor_id);

-- What can have an extended property, with the names that sp_addextendedproperty takes.
DROP VIEW IF EXISTS __pql_property_targets;
CREATE VIEW __pql_property_targets AS
WITH objects AS (
    SELECT o.object_id, s.name AS schema_name, o.name, o.parent_object_id AS parent, rtrim(o.type) AS type,
           CASE rtrim(o.type) WHEN 'U' THEN 'TABLE' WHEN 'V' THEN 'VIEW' WHEN 'P' THEN 'PROCEDURE' WHEN 'FN' THEN 'FUNCTION' WHEN 'IF' THEN 'FUNCTION'
               WHEN 'TF' THEN 'FUNCTION' WHEN 'SO' THEN 'SEQUENCE' WHEN 'SN' THEN 'SYNONYM' WHEN 'TR' THEN 'TRIGGER'
               WHEN 'PK' THEN 'CONSTRAINT' WHEN 'UQ' THEN 'CONSTRAINT' WHEN 'C' THEN 'CONSTRAINT' WHEN 'D' THEN 'CONSTRAINT' WHEN 'F' THEN 'CONSTRAINT' END AS kind
    FROM __view_sys_objects o JOIN __sys_schemas s ON s.schema_id = o.schema_id
    WHERE o.object_id > 0
), tops AS (SELECT * FROM objects WHERE kind NOT IN ('TRIGGER', 'CONSTRAINT'))
SELECT 0 AS class, 0 AS major_id, 0 AS minor_id, NULL AS level0type, NULL AS level0name, NULL AS level1type, NULL AS level1name, NULL AS level2type, NULL AS level2name
UNION ALL SELECT 3, schema_id, 0, 'SCHEMA', name, NULL, NULL, NULL, NULL FROM __sys_schemas WHERE schema_id NOT IN (3, 4)
UNION ALL SELECT 4, principal_id, 0, 'USER', name, NULL, NULL, NULL, NULL FROM __sys_principals
    WHERE principal_id > 4 AND NOT is_fixed_role AND lower(name) NOT IN ('dbo', 'guest', 'sys', 'information_schema', 'public')
UNION ALL SELECT 6, t.user_type_id, 0, 'TYPE', t.name, NULL, NULL, NULL, NULL FROM __view_sys_types t WHERE t.is_user_defined
UNION ALL SELECT 6, t.user_type_id, 0, 'SCHEMA', s.name, 'TYPE', t.name, NULL, NULL FROM __view_sys_types t JOIN __sys_schemas s USING (schema_id) WHERE t.is_user_defined
UNION ALL SELECT 1, object_id, 0, 'TRIGGER', name, NULL, NULL, NULL, NULL FROM __view_sys_triggers WHERE parent_class = 0
UNION ALL SELECT 20, data_space_id, 0, 'FILEGROUP', name, NULL, NULL, NULL, NULL FROM __view_sys_filegroups
UNION ALL SELECT 1, object_id, 0, 'SCHEMA', schema_name, kind, name, NULL, NULL FROM tops
UNION ALL SELECT 1, o.object_id, c.column_id, 'SCHEMA', o.schema_name, o.kind, o.name, 'COLUMN', c.name FROM tops o JOIN __view_sys_columns c USING (object_id)
UNION ALL SELECT 2, o.object_id, p.parameter_id, 'SCHEMA', o.schema_name, o.kind, o.name, 'PARAMETER', p.name FROM tops o JOIN __view_sys_parameters p USING (object_id) WHERE p.parameter_id > 0
UNION ALL SELECT 7, o.object_id, i.index_id, 'SCHEMA', o.schema_name, o.kind, o.name, 'INDEX', i.name FROM tops o JOIN __view_sys_indexes i USING (object_id) WHERE i.name IS NOT NULL
UNION ALL SELECT 1, c.object_id, 0, 'SCHEMA', o.schema_name, o.kind, o.name, c.kind, c.name FROM objects c JOIN tops o ON o.object_id = c.parent WHERE c.kind IN ('CONSTRAINT', 'TRIGGER');

DROP VIEW IF EXISTS __view_sys_partitions;
CREATE VIEW __view_sys_partitions AS
WITH places AS (
    SELECT t.object_id, 0 AS index_id, NULL AS filter_definition, t.partition_scheme, t.partition_column, 0 AS columnstore
    FROM __sys_tables t
    WHERE NOT EXISTS (
        SELECT 1 FROM __sys_indexes i WHERE i.object_id = t.object_id AND i.index_id = 1
    )
    UNION ALL
    SELECT object_id, index_id, filter_definition, partition_scheme, partition_column, kind IS NOT NULL
    FROM __sys_indexes WHERE kind IS NULL OR kind NOT IN (3, 4)
),
numbered AS (
    SELECT object_id, index_id, 1 AS partition_number, tsql_table_rows(object_id, filter_definition) AS rows, columnstore
    FROM places WHERE partition_scheme IS NULL
    UNION ALL
    SELECT p.object_id, p.index_id, n.partition_number,
           tsql_partition_rows(p.object_id, p.filter_definition, c.name, f.expression, n.partition_number) AS rows, p.columnstore
    FROM places p
    JOIN __sys_partition_schemes s ON s.data_space_id = p.partition_scheme
    JOIN __sys_partition_functions f ON f.function_id = s.function_id
    JOIN __sys_columns c ON c.object_id = p.object_id AND c.column_id = p.partition_column
    JOIN (SELECT function_id, 1 AS partition_number FROM __sys_partition_functions
          UNION ALL SELECT function_id, boundary_id + 1 FROM __sys_partition_range_values) n ON n.function_id = f.function_id
)
SELECT
    (4000000 + object_id * 10 + index_id + (partition_number - 1) * 1000000000000) AS partition_id,
    object_id,
    index_id,
    partition_number,
    (4000000 + object_id * 10 + index_id + (partition_number - 1) * 1000000000000) AS hobt_id,
    rows,
    0 AS filestream_filegroup_id,
    3 * columnstore AS data_compression,
    CASE WHEN columnstore THEN 'COLUMNSTORE' ELSE 'NONE' END AS data_compression_desc,
    0 AS xml_compression,
    'OFF' AS xml_compression_desc
FROM numbered;

DROP VIEW IF EXISTS __view_sys_allocation_units;
CREATE VIEW __view_sys_allocation_units AS
SELECT *, CAST(NULL AS INTEGER) AS "data_space_id"
FROM (
SELECT
    p.partition_id AS allocation_unit_id,
    1 AS type,
    'IN_ROW_DATA' AS type_desc,
    p.partition_id AS container_id,
    0 AS total_pages,
    0 AS used_pages,
    0 AS data_pages
FROM __view_sys_partitions p
);

DROP VIEW IF EXISTS __view_sys_database_files;
CREATE VIEW __view_sys_database_files AS
SELECT *, 0 AS "is_persistent_log_buffer"
FROM (
SELECT 1 AS file_id, CAST(NULL AS TEXT) AS file_guid, 0 AS type, 'ROWS' AS type_desc,
       1 AS data_space_id, tsql_db_name() AS name, (tsql_db_name() || '.db') AS physical_name,
       0 AS state, 'ONLINE' AS state_desc, 1024 AS size, -1 AS max_size, 128 AS growth,
       0 AS is_media_read_only, 0 AS is_read_only, 0 AS is_sparse, 0 AS is_percent_growth,
       0 AS is_name_reserved, CAST(NULL AS TEXT) AS create_lsn, CAST(NULL AS TEXT) AS drop_lsn,
       CAST(NULL AS TEXT) AS read_only_lsn, CAST(NULL AS TEXT) AS read_write_lsn,
       CAST(NULL AS TEXT) AS differential_base_lsn, CAST(NULL AS TEXT) AS differential_base_guid,
       CAST(NULL AS TEXT) AS differential_base_time, CAST(NULL AS TEXT) AS redo_start_lsn,
       CAST(NULL AS TEXT) AS redo_start_fork_guid, CAST(NULL AS TEXT) AS redo_target_lsn,
       CAST(NULL AS TEXT) AS redo_target_fork_guid, CAST(NULL AS TEXT) AS backup_lsn
UNION ALL
SELECT 2 AS file_id, CAST(NULL AS TEXT) AS file_guid, 1 AS type, 'LOG' AS type_desc,
       0 AS data_space_id, (tsql_db_name() || '_log') AS name, (tsql_db_name() || '.db-wal') AS physical_name,
       0 AS state, 'ONLINE' AS state_desc, 256 AS size, -1 AS max_size, 128 AS growth,
       0 AS is_media_read_only, 0 AS is_read_only, 0 AS is_sparse, 0 AS is_percent_growth,
       0 AS is_name_reserved, CAST(NULL AS TEXT) AS create_lsn, CAST(NULL AS TEXT) AS drop_lsn,
       CAST(NULL AS TEXT) AS read_only_lsn, CAST(NULL AS TEXT) AS read_write_lsn,
       CAST(NULL AS TEXT) AS differential_base_lsn, CAST(NULL AS TEXT) AS differential_base_guid,
       CAST(NULL AS TEXT) AS differential_base_time, CAST(NULL AS TEXT) AS redo_start_lsn,
       CAST(NULL AS TEXT) AS redo_start_fork_guid, CAST(NULL AS TEXT) AS redo_target_lsn,
       CAST(NULL AS TEXT) AS redo_target_fork_guid, CAST(NULL AS TEXT) AS backup_lsn
);

DROP VIEW IF EXISTS __view_sys_master_files;
CREATE VIEW __view_sys_master_files AS
SELECT *, 0 AS "is_persistent_log_buffer"
FROM (
SELECT d.database_id AS database_id, 1 AS file_id, CAST(NULL AS TEXT) AS file_guid,
       0 AS type, 'ROWS' AS type_desc, 1 AS data_space_id,
       d.name AS name, (d.name || '.db') AS physical_name, 0 AS state, 'ONLINE' AS state_desc,
       1024 AS size, -1 AS max_size, 128 AS growth,
       0 AS is_media_read_only, 0 AS is_read_only, 0 AS is_sparse, 0 AS is_percent_growth,
       0 AS is_name_reserved, CAST(NULL AS TEXT) AS create_lsn, CAST(NULL AS TEXT) AS drop_lsn,
       CAST(NULL AS TEXT) AS read_only_lsn, CAST(NULL AS TEXT) AS read_write_lsn,
       CAST(NULL AS TEXT) AS differential_base_lsn, CAST(NULL AS TEXT) AS differential_base_guid,
       CAST(NULL AS TEXT) AS differential_base_time, CAST(NULL AS TEXT) AS redo_start_lsn,
       CAST(NULL AS TEXT) AS redo_start_fork_guid, CAST(NULL AS TEXT) AS redo_target_lsn,
       CAST(NULL AS TEXT) AS redo_target_fork_guid, CAST(NULL AS TEXT) AS backup_lsn,
       CAST(NULL AS INTEGER) AS credential_id
FROM __sys_databases_cache d
);

DROP VIEW IF EXISTS __view_sys_server_principals;
CREATE VIEW __view_sys_server_principals AS
SELECT *, CAST(NULL AS TEXT) AS "tenant_id"
FROM (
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
FROM __sys_server_principals_cache
);

DROP VIEW IF EXISTS __view_sys_servers;
CREATE VIEW __view_sys_servers AS
SELECT server_id, name, product, provider, data_source, CAST(NULL AS TEXT) AS location,
       CAST(NULL AS TEXT) AS provider_string, catalog, 0 AS connect_timeout, 0 AS query_timeout,
       is_linked, 0 AS is_remote_login_enabled, 0 AS is_rpc_out_enabled, is_data_access_enabled,
       0 AS is_collation_compatible, 1 AS uses_remote_collation,
       CAST(NULL AS TEXT) AS collation_name, 0 AS lazy_schema_validation,
       0 AS is_system, 0 AS is_publisher, 0 AS is_subscriber, 0 AS is_distributor,
       0 AS is_nonsql_subscriber, 0 AS is_remote_proc_transaction_promotion_enabled,
       '2026-01-01 00:00:00' AS modify_date, 0 AS is_rda_server
FROM __sys_servers_cache;

DROP VIEW IF EXISTS __view_sys_sysprocesses;
CREATE VIEW __view_sys_sysprocesses AS
SELECT s.value ->> 'id' AS spid, 0 AS kpid, COALESCE(s.value ->> '$.wait.blocker', 0) AS blocked, CAST(X'0000' AS BLOB) AS waittype,
       COALESCE(s.value ->> '$.wait.ms', 0) AS waittime,
       COALESCE(s.value ->> '$.wait.type', CASE s.value ->> 'running' WHEN 1 THEN 'SOS_SCHEDULER_YIELD' ELSE 'MISCELLANEOUS' END) AS lastwaittype,
       CASE WHEN s.value ->> '$.wait.row' = 1 THEN 'KEY: ' || (SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = s.value ->> '$.wait.db' COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1) || ':' || (4000000 + (s.value ->> '$.wait.object') * 10 + EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = s.value ->> '$.wait.object' AND i.index_id = 1)) || ' ' || (s.value ->> '$.wait.description')
            WHEN s.value -> '$.wait' <> 'null' THEN 'OBJECT: ' || (SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = s.value ->> '$.wait.db' COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1) || ':' || COALESCE(s.value ->> '$.wait.object', 0) || ':0 '
            ELSE '' END AS waitresource,
       COALESCE((SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = s.value ->> 'db' COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1) AS dbid,
       1 AS uid, 0 AS cpu, 0 AS physical_io, 0 AS memusage, s.value ->> 'login_time' AS login_time, s.value ->> 'started' AS last_batch,
       0 AS ecid, s.value ->> 'open_tran' AS open_tran,
       CASE s.value ->> 'status' WHEN 'running' THEN 'runnable' ELSE s.value ->> 'status' END AS status, CAST(X'01' AS BLOB) AS sid,
       s.value ->> 'host' AS hostname, s.value ->> 'program' AS program_name, s.value ->> 'host_id' AS hostprocess, s.value ->> 'command' AS cmd,
       '' AS nt_domain, '' AS nt_username, '000000000000' AS net_address, 'TCP/IP' AS net_library, s.value ->> 'login' AS loginame,
       COALESCE(unhex(s.value ->> 'context'), CAST(X'00' AS BLOB)) AS context_info, CAST(X'00' AS BLOB) AS sql_handle,
       0 AS stmt_start, 0 AS stmt_end, 0 AS request_id, NULL AS page_resource
FROM json_each(tsql_sessions()) s;

DROP VIEW IF EXISTS __view_sys_dm_exec_sessions;
CREATE VIEW __view_sys_dm_exec_sessions AS
SELECT s.value ->> 'id' AS session_id, s.value ->> 'login_time' AS login_time, s.value ->> 'host' AS host_name, s.value ->> 'program' AS program_name,
       CAST(s.value ->> 'host_id' AS INTEGER) AS host_process_id, 4 AS client_version,
       'Core Microsoft SqlClient Data Provider' AS client_interface_name, CAST(X'01' AS BLOB) AS security_id,
       s.value ->> 'login' AS login_name, '' AS nt_domain, '' AS nt_user_name,
       CASE s.value ->> 'running' WHEN 1 THEN 'running' ELSE 'sleeping' END AS status, unhex(s.value ->> 'context') AS context_info,
       0 AS cpu_time, 1 AS memory_usage, 0 AS total_scheduled_time, 0 AS total_elapsed_time, 4 AS endpoint_id,
       s.value ->> 'started' AS last_request_start_time, s.value ->> 'finished' AS last_request_end_time,
       0 AS reads, 0 AS writes, 0 AS logical_reads, 1 AS is_user_process,
       s.value ->> 'text_size' AS text_size,
       s.value ->> 'language' AS language,
       s.value ->> 'date_format' AS date_format,
       s.value ->> 'date_first' AS date_first,
       s.value ->> 'quoted_identifier' AS quoted_identifier,
       s.value ->> 'arithabort' AS arithabort,
       s.value ->> 'ansi_null_dflt_on' AS ansi_null_dflt_on,
       s.value ->> 'ansi_defaults' AS ansi_defaults,
       s.value ->> 'ansi_warnings' AS ansi_warnings,
       s.value ->> 'ansi_padding' AS ansi_padding,
       s.value ->> 'ansi_nulls' AS ansi_nulls,
       s.value ->> 'concat_null_yields_null' AS concat_null_yields_null,
       s.value ->> 'isolation' AS transaction_isolation_level, s.value ->> 'lock_timeout' AS lock_timeout,
       s.value ->> 'deadlock_priority' AS deadlock_priority, s.value ->> 'row_count' AS row_count, s.value ->> 'prev_error' AS prev_error,
       CAST(X'01' AS BLOB) AS original_security_id, s.value ->> 'login' AS original_login_name,
       CAST(NULL AS TEXT) AS last_successful_logon, CAST(NULL AS TEXT) AS last_unsuccessful_logon,
       CAST(NULL AS INTEGER) AS unsuccessful_logons, 2 AS group_id,
       COALESCE((SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = s.value ->> 'db' COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1) AS database_id,
       1 AS authenticating_database_id, s.value ->> 'open_tran' AS open_transaction_count, 0 AS page_server_reads,
       CAST(NULL AS BLOB) AS contained_availability_group_id
FROM json_each(tsql_sessions()) s;

DROP VIEW IF EXISTS __view_sys_sysdatabases;
CREATE VIEW __view_sys_sysdatabases AS
SELECT name, database_id AS dbid, X'01' AS sid, 0 AS mode, 0 AS status,
       0 AS status2, create_date AS crdate, '1900-01-01 00:00:00.000' AS reserved,
       0 AS category, compatibility_level AS cmptlevel, '' AS filename, 957 AS version
FROM __sys_databases_cache;

DROP VIEW IF EXISTS __view_sys_dm_exec_connections;
CREATE VIEW __view_sys_dm_exec_connections AS
SELECT s.value ->> 'id' AS session_id, s.value ->> 'id' AS most_recent_session_id, s.value ->> 'login_time' AS connect_time,
       'TCP' AS net_transport, 'TSQL' AS protocol_type, 1946157060 AS protocol_version, 4 AS endpoint_id,
       'FALSE' AS encrypt_option, 'SQL' AS auth_scheme, 0 AS node_affinity, 0 AS num_reads, 0 AS num_writes,
       s.value ->> 'started' AS last_read, s.value ->> 'finished' AS last_write, 4096 AS net_packet_size,
       '127.0.0.1' AS client_net_address, 0 AS client_tcp_port, '127.0.0.1' AS local_net_address,
       1434 AS local_tcp_port, printf('00000000-0000-0000-0000-%012X', s.value ->> 'id') AS connection_id,
       NULL AS parent_connection_id,
       unhex(s.value ->> 'handle') AS most_recent_sql_handle
FROM json_each(tsql_sessions()) s;

DROP VIEW IF EXISTS __view_sys_dm_exec_requests;
CREATE VIEW __view_sys_dm_exec_requests AS
SELECT s.value ->> 'id' AS session_id, 0 AS request_id, s.value ->> 'started' AS start_time, s.value ->> 'status' AS status,
       s.value ->> 'command' AS command, unhex(s.value ->> 'handle') AS sql_handle,
       0 AS statement_start_offset, -1 AS statement_end_offset, NULL AS plan_handle,
       COALESCE((SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = s.value ->> 'db' COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1) AS database_id,
       1 AS user_id, NULL AS connection_id, COALESCE(s.value ->> '$.wait.blocker', 0) AS blocking_session_id,
       s.value ->> '$.wait.type' AS wait_type, COALESCE(s.value ->> '$.wait.ms', 0) AS wait_time,
       COALESCE(s.value ->> '$.wait.type', 'SOS_SCHEDULER_YIELD') AS last_wait_type,
       CASE WHEN s.value ->> '$.wait.row' = 1 THEN 'KEY: ' || (SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = s.value ->> '$.wait.db' COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1) || ':' || (4000000 + (s.value ->> '$.wait.object') * 10 + EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = s.value ->> '$.wait.object' AND i.index_id = 1)) || ' ' || (s.value ->> '$.wait.description')
            WHEN s.value -> '$.wait' <> 'null' THEN 'OBJECT: ' || (SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = s.value ->> '$.wait.db' COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1) || ':' || COALESCE(s.value ->> '$.wait.object', 0) || ':0 '
            ELSE '' END AS wait_resource,
       s.value ->> 'open_tran' AS open_transaction_count, 1 AS open_resultset_count,
       s.value ->> 'transaction' AS transaction_id,
       unhex(s.value ->> 'context') AS context_info,
       0 AS percent_complete, 0 AS estimated_completion_time, 0 AS cpu_time, s.value ->> 'elapsed' AS total_elapsed_time,
       0 AS scheduler_id, NULL AS task_address, 0 AS reads, 0 AS writes, 0 AS logical_reads,
       s.value ->> 'text_size' AS text_size,
       s.value ->> 'language' AS language,
       s.value ->> 'date_format' AS date_format,
       s.value ->> 'date_first' AS date_first,
       s.value ->> 'quoted_identifier' AS quoted_identifier,
       s.value ->> 'arithabort' AS arithabort,
       s.value ->> 'ansi_null_dflt_on' AS ansi_null_dflt_on,
       s.value ->> 'ansi_defaults' AS ansi_defaults,
       s.value ->> 'ansi_warnings' AS ansi_warnings,
       s.value ->> 'ansi_padding' AS ansi_padding,
       s.value ->> 'ansi_nulls' AS ansi_nulls,
       s.value ->> 'concat_null_yields_null' AS concat_null_yields_null,
       s.value ->> 'isolation' AS transaction_isolation_level, s.value ->> 'lock_timeout' AS lock_timeout,
       s.value ->> 'deadlock_priority' AS deadlock_priority, s.value ->> 'row_count' AS row_count, s.value ->> 'prev_error' AS prev_error, 0 AS nest_level, 0 AS granted_query_memory,
       0 AS executing_managed_code, 2 AS group_id, NULL AS query_hash, NULL AS query_plan_hash,
       NULL AS statement_sql_handle, NULL AS statement_context_id, 0 AS dop, NULL AS parallel_worker_count,
       NULL AS external_script_request_id, 0 AS is_resumable, NULL AS page_resource, 0 AS page_server_reads,
       NULL AS dist_statement_id, NULL AS label
FROM json_each(tsql_sessions()) s WHERE s.value ->> 'running' = 1;

DROP VIEW IF EXISTS __view_sys_dm_db_index_usage_stats;
CREATE VIEW __view_sys_dm_db_index_usage_stats AS
SELECT COALESCE((SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1) AS database_id,
       object_id AS object_id, index_id AS index_id, 0 AS user_seeks, 0 AS user_scans, 0 AS user_lookups,
       0 AS user_updates, NULL AS last_user_seek, NULL AS last_user_scan, NULL AS last_user_lookup,
       NULL AS last_user_update, 0 AS system_seeks, 0 AS system_scans, 0 AS system_lookups, 0 AS system_updates,
       NULL AS last_system_seek, NULL AS last_system_scan, NULL AS last_system_lookup,
       NULL AS last_system_update
FROM __sys_indexes;

DROP VIEW IF EXISTS __view_sys_fulltext_catalogs;
CREATE VIEW __view_sys_fulltext_catalogs AS
SELECT *, CAST(NULL AS TEXT) AS "path", 0 AS "is_accent_sensitivity_on", CAST(NULL AS INTEGER) AS "data_space_id", CAST(NULL AS INTEGER) AS "file_id", CAST(NULL AS INTEGER) AS "principal_id", 0 AS "is_importing"
FROM (
SELECT fulltext_catalog_id, name, is_default FROM __sys_fulltext_catalogs
);

DROP VIEW IF EXISTS __view_sys_spt_tablecollations_view;

DROP VIEW IF EXISTS __view_sys_fulltext_indexes;
CREATE VIEW __view_sys_fulltext_indexes AS
SELECT *, CAST(NULL AS TEXT) AS "change_tracking_state", CAST(NULL AS TEXT) AS "change_tracking_state_desc", 0 AS "has_crawl_completed", '' AS "crawl_type", CAST(NULL AS TEXT) AS "crawl_type_desc", CAST(NULL AS TEXT) AS "crawl_start_date", CAST(NULL AS TEXT) AS "crawl_end_date", CAST(NULL AS BLOB) AS "incremental_timestamp", CAST(NULL AS INTEGER) AS "stoplist_id", CAST(NULL AS INTEGER) AS "property_list_id", 0 AS "data_space_id"
FROM (
SELECT object_id, unique_index_id, fulltext_catalog_id, is_enabled FROM __sys_fulltext_indexes
);

DROP VIEW IF EXISTS __view_sys_service_message_types;
CREATE VIEW __view_sys_service_message_types AS
SELECT *, CAST(NULL AS INTEGER) AS "principal_id", CAST(NULL AS TEXT) AS "validation_desc", CAST(NULL AS INTEGER) AS "xml_collection_id"
FROM (
SELECT message_type_id, name, validation FROM __sys_service_message_types
);

DROP VIEW IF EXISTS __view_sys_service_contracts;
CREATE VIEW __view_sys_service_contracts AS
SELECT *, CAST(NULL AS INTEGER) AS "principal_id"
FROM (
SELECT service_contract_id, name FROM __sys_service_contracts
);

DROP VIEW IF EXISTS __view_sys_service_queues;
CREATE VIEW __view_sys_service_queues AS
SELECT *, CAST(NULL AS INTEGER) AS "principal_id", '1900-01-01 00:00:00.000' AS "create_date", '1900-01-01 00:00:00.000' AS "modify_date", 0 AS "is_ms_shipped", 0 AS "is_published", 0 AS "is_schema_published", CAST(NULL AS INTEGER) AS "max_readers", CAST(NULL AS TEXT) AS "activation_procedure", CAST(NULL AS INTEGER) AS "execute_as_principal_id", 0 AS "is_activation_enabled", 0 AS "is_retention_enabled", CAST(NULL AS INTEGER) AS "is_poison_message_handling_enabled"
FROM (
SELECT name, object_id, schema_id, 0 AS parent_object_id,
       ('SQ' COLLATE SQL_Latin1_General_CP1_CI_AS) AS type, 'SERVICE_QUEUE' AS type_desc,
       is_receive_enabled, is_enqueue_enabled
FROM __sys_service_queues
);

DROP VIEW IF EXISTS __view_sys_services;
CREATE VIEW __view_sys_services AS
SELECT *, CAST(NULL AS INTEGER) AS "principal_id"
FROM (
SELECT service_id, name, service_queue_id FROM __sys_services
);

DROP VIEW IF EXISTS __view_sys_time_zone_info;
CREATE VIEW __view_sys_time_zone_info AS
SELECT name, current_utc_offset, is_currently_dst FROM __sys_time_zone_info;

DROP VIEW IF EXISTS __view_sys_change_tracking_databases;
CREATE VIEW __view_sys_change_tracking_databases AS
SELECT d.database_id, s.auto_cleanup AS is_auto_cleanup_on, tsql_db_option(d.name, 'change_retention', 2) AS retention_period,
       tsql_db_option(d.name, 'change_retention_units', 3) AS retention_period_units,
       CASE tsql_db_option(d.name, 'change_retention_units', 3) WHEN 1 THEN 'MINUTES' WHEN 2 THEN 'HOURS' ELSE 'DAYS' END AS retention_period_units_desc,
       NULL AS max_cleanup_version
FROM __sys_ct_state s JOIN __sys_databases_cache d ON d.name = tsql_db_name() WHERE s.enabled = 1;

DROP VIEW IF EXISTS __view_sys_change_tracking_tables;
CREATE VIEW __view_sys_change_tracking_tables AS
SELECT object_id, track_columns_updated AS is_track_columns_updated_on, min_valid_version, begin_version, NULL AS cleanup_version
FROM __sys_ct_tables;

DROP VIEW IF EXISTS __view_cdc_change_tables;
DROP VIEW IF EXISTS __view_sys_dm_database_encryption_keys;
CREATE VIEW __view_sys_dm_database_encryption_keys AS
SELECT *, CAST(NULL AS TEXT) AS "regenerate_date", CAST(NULL AS TEXT) AS "modify_date", CAST(NULL AS TEXT) AS "set_date", CAST(NULL AS TEXT) AS "opened_date", CAST(NULL AS BLOB) AS "encryptor_thumbprint", CAST(NULL AS TEXT) AS "encryptor_type", CAST(NULL AS REAL) AS "percent_complete", CAST(NULL AS TEXT) AS "encryption_state_desc", CAST(NULL AS INTEGER) AS "encryption_scan_state", CAST(NULL AS TEXT) AS "encryption_scan_state_desc", CAST(NULL AS TEXT) AS "encryption_scan_modify_date"
FROM (
SELECT database_id, database_name, encryption_state, key_algorithm, key_length, encryptor_name, create_date
FROM __sys_tde_keys
);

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
SELECT *, CAST(NULL AS INTEGER) AS "principal_id", '1900-01-01 00:00:00.000' AS "modify_date", NULL AS "key_thumbprint", CAST(NULL AS TEXT) AS "provider_type", CAST(NULL AS TEXT) AS "cryptographic_provider_guid", NULL AS "cryptographic_provider_algid"
FROM (
SELECT id AS symmetric_key_id, '##MS_DatabaseMasterKey##' AS name, 256 AS key_length, 'AES_256' AS key_algorithm, create_date, X'00000000000000000000000000000000' AS key_guid, 'AES_256' AS algorithm_desc
FROM __sys_master_keys
UNION ALL
SELECT symmetric_key_id + 100 AS symmetric_key_id, name, key_length, key_algorithm, create_date, key_guid, key_algorithm AS algorithm_desc
FROM __sys_symmetric_keys
);

DROP VIEW IF EXISTS __view_sys_column_master_keys;
CREATE VIEW __view_sys_column_master_keys AS
SELECT *, '1900-01-01 00:00:00.000' AS "modify_date", 0 AS "allow_enclave_computations", CAST(NULL AS BLOB) AS "signature"
FROM (
SELECT column_master_key_id, name, key_store_provider_name, key_path, create_date
FROM __sys_column_master_keys
);

DROP VIEW IF EXISTS __view_sys_column_encryption_keys;
CREATE VIEW __view_sys_column_encryption_keys AS
SELECT *, '1900-01-01 00:00:00.000' AS "modify_date"
FROM (
SELECT column_encryption_key_id, name, create_date
FROM __sys_column_encryption_keys
);

DROP VIEW IF EXISTS __view_sys_column_encryption_key_values;
CREATE VIEW __view_sys_column_encryption_key_values AS
SELECT column_encryption_key_id, column_master_key_id, encrypted_value, encryption_algorithm_name
FROM __sys_column_encryption_key_values;

DROP VIEW IF EXISTS __view_sys_query_store_query_text;
CREATE VIEW __view_sys_query_store_query_text AS
SELECT *, CAST(NULL AS BLOB) AS "statement_sql_handle", 0 AS "is_part_of_encrypted_module", 0 AS "has_restricted_text"
FROM (
SELECT query_text_id, query_sql_text
FROM __sys_query_store_query_text
);

DROP VIEW IF EXISTS __view_sys_query_store_query;
CREATE VIEW __view_sys_query_store_query AS
SELECT *, 0 AS "context_settings_id", CAST(NULL AS BLOB) AS "batch_sql_handle", X'' AS "query_hash", 0 AS "is_internal_query", 0 AS "query_parameterization_type", CAST(NULL AS TEXT) AS "query_parameterization_type_desc", '1900-01-01 00:00:00.0000000 +00:00' AS "initial_compile_start_time", CAST(NULL AS TEXT) AS "last_compile_start_time", CAST(NULL AS BLOB) AS "last_compile_batch_sql_handle", CAST(NULL AS INTEGER) AS "last_compile_batch_offset_start", CAST(NULL AS INTEGER) AS "last_compile_batch_offset_end", CAST(NULL AS REAL) AS "avg_compile_duration", CAST(NULL AS INTEGER) AS "last_compile_duration", CAST(NULL AS REAL) AS "avg_bind_duration", CAST(NULL AS INTEGER) AS "last_bind_duration", CAST(NULL AS REAL) AS "avg_bind_cpu_time", CAST(NULL AS INTEGER) AS "last_bind_cpu_time", CAST(NULL AS REAL) AS "avg_optimize_duration", CAST(NULL AS INTEGER) AS "last_optimize_duration", CAST(NULL AS REAL) AS "avg_optimize_cpu_time", CAST(NULL AS INTEGER) AS "last_optimize_cpu_time", CAST(NULL AS REAL) AS "avg_compile_memory_kb", CAST(NULL AS INTEGER) AS "last_compile_memory_kb", CAST(NULL AS INTEGER) AS "max_compile_memory_kb", CAST(NULL AS INTEGER) AS "is_clouddb_internal_query"
FROM (
SELECT query_id, query_text_id, object_id, count_compiles, last_execution_time
FROM __sys_query_store_query
);

DROP VIEW IF EXISTS __view_sys_query_store_plan;
CREATE VIEW __view_sys_query_store_plan AS
SELECT *, CAST(NULL AS INTEGER) AS "plan_group_id", CAST(NULL AS TEXT) AS "engine_version", 0 AS "compatibility_level", X'' AS "query_plan_hash", 0 AS "is_online_index_plan", 0 AS "is_trivial_plan", 0 AS "is_parallel_plan", 0 AS "is_natively_compiled", 0 AS "force_failure_count", 0 AS "last_force_failure_reason", CAST(NULL AS TEXT) AS "last_force_failure_reason_desc", CAST(NULL AS INTEGER) AS "count_compiles", '1900-01-01 00:00:00.0000000 +00:00' AS "initial_compile_start_time", CAST(NULL AS TEXT) AS "last_compile_start_time", CAST(NULL AS REAL) AS "avg_compile_duration", CAST(NULL AS INTEGER) AS "last_compile_duration", 0 AS "plan_forcing_type", CAST(NULL AS TEXT) AS "plan_forcing_type_desc", 0 AS "has_compile_replay_script", 0 AS "is_optimized_plan_forcing_disabled", 0 AS "plan_type", CAST(NULL AS TEXT) AS "plan_type_desc"
FROM (
SELECT plan_id, query_id, query_plan, is_forced_plan, last_execution_time
FROM __sys_query_store_plan
);

DROP VIEW IF EXISTS __view_sys_query_store_runtime_stats;
CREATE VIEW __view_sys_query_store_runtime_stats AS
SELECT *, 0 AS "runtime_stats_interval_id", 0 AS "execution_type", CAST(NULL AS TEXT) AS "execution_type_desc", '1900-01-01 00:00:00.0000000 +00:00' AS "first_execution_time", 0 AS "min_duration", 0 AS "max_duration", CAST(NULL AS REAL) AS "stdev_duration", CAST(NULL AS REAL) AS "avg_cpu_time", 0 AS "last_cpu_time", 0 AS "min_cpu_time", 0 AS "max_cpu_time", CAST(NULL AS REAL) AS "stdev_cpu_time", 0 AS "last_logical_io_reads", 0 AS "min_logical_io_reads", 0 AS "max_logical_io_reads", CAST(NULL AS REAL) AS "stdev_logical_io_reads", CAST(NULL AS REAL) AS "avg_logical_io_writes", 0 AS "last_logical_io_writes", 0 AS "min_logical_io_writes", 0 AS "max_logical_io_writes", CAST(NULL AS REAL) AS "stdev_logical_io_writes", CAST(NULL AS REAL) AS "avg_physical_io_reads", 0 AS "last_physical_io_reads", 0 AS "min_physical_io_reads", 0 AS "max_physical_io_reads", CAST(NULL AS REAL) AS "stdev_physical_io_reads", CAST(NULL AS REAL) AS "avg_clr_time", 0 AS "last_clr_time", 0 AS "min_clr_time", 0 AS "max_clr_time", CAST(NULL AS REAL) AS "stdev_clr_time", CAST(NULL AS REAL) AS "avg_dop", 0 AS "last_dop", 0 AS "min_dop", 0 AS "max_dop", CAST(NULL AS REAL) AS "stdev_dop", CAST(NULL AS REAL) AS "avg_query_max_used_memory", 0 AS "last_query_max_used_memory", 0 AS "min_query_max_used_memory", 0 AS "max_query_max_used_memory", CAST(NULL AS REAL) AS "stdev_query_max_used_memory", CAST(NULL AS REAL) AS "avg_rowcount", 0 AS "last_rowcount", 0 AS "min_rowcount", 0 AS "max_rowcount", CAST(NULL AS REAL) AS "stdev_rowcount", CAST(NULL AS REAL) AS "avg_num_physical_io_reads", CAST(NULL AS INTEGER) AS "last_num_physical_io_reads", CAST(NULL AS INTEGER) AS "min_num_physical_io_reads", CAST(NULL AS INTEGER) AS "max_num_physical_io_reads", CAST(NULL AS REAL) AS "stdev_num_physical_io_reads", CAST(NULL AS REAL) AS "avg_log_bytes_used", CAST(NULL AS INTEGER) AS "last_log_bytes_used", CAST(NULL AS INTEGER) AS "min_log_bytes_used", CAST(NULL AS INTEGER) AS "max_log_bytes_used", CAST(NULL AS REAL) AS "stdev_log_bytes_used", CAST(NULL AS REAL) AS "avg_tempdb_space_used", CAST(NULL AS INTEGER) AS "last_tempdb_space_used", CAST(NULL AS INTEGER) AS "min_tempdb_space_used", CAST(NULL AS INTEGER) AS "max_tempdb_space_used", CAST(NULL AS REAL) AS "stdev_tempdb_space_used", CAST(NULL AS REAL) AS "avg_page_server_io_reads", CAST(NULL AS INTEGER) AS "last_page_server_io_reads", CAST(NULL AS INTEGER) AS "min_page_server_io_reads", CAST(NULL AS INTEGER) AS "max_page_server_io_reads", CAST(NULL AS REAL) AS "stdev_page_server_io_reads", 0 AS "replica_group_id"
FROM (
SELECT runtime_stats_id, plan_id, count_executions, avg_duration, last_duration, avg_logical_io_reads, last_execution_time
FROM __sys_query_store_runtime_stats
);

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
WITH objects AS MATERIALIZED (
    SELECT object_id, schema_id, name FROM __sys_tables
    UNION ALL SELECT object_id, schema_id, name FROM __sys_modules
    UNION ALL SELECT object_id, schema_id, name FROM __view_sys_synonyms
    UNION ALL SELECT object_id, schema_id, name FROM __view_sys_sequences
), expressions AS (
    SELECT object_id AS id, 0 AS minor_id, parent_object_id AS table_id, tsql_expression_dependencies(definition) AS uses
    FROM __view_sys_check_constraints
    UNION ALL
    SELECT object_id, 0, parent_object_id, tsql_expression_dependencies(definition) FROM __view_sys_default_constraints
    UNION ALL
    SELECT object_id, column_id, object_id, tsql_expression_dependencies(definition) FROM __view_sys_computed_columns
), uses AS (
    SELECT m.object_id AS id, 0 AS minor_id, 0 AS bound, m.schema_id AS schema_id, NULL AS table_id, d.value AS use
    FROM __sys_modules m, json_each(tsql_module_dependencies(m.definition)) d
    WHERE NOT EXISTS (SELECT 1 FROM __sys_module_dependencies b WHERE b.object_id = m.object_id)
    UNION ALL
    SELECT e.id, e.minor_id, 1, t.schema_id, e.table_id, d.value
    FROM expressions e JOIN __sys_tables t ON t.object_id = e.table_id, json_each(e.uses) d
), named AS (
    SELECT id, minor_id, bound, schema_id, table_id, use ->> 0 AS class, use ->> 1 AS server_name, use ->> 2 AS database_name,
           use ->> 3 AS schema_name, use ->> 4 AS name, use ->> 5 AS caller_dependent, use ->> 6 AS ambiguous
    FROM uses
), found AS (
    SELECT n.*, CASE
        WHEN class <> 1 OR caller_dependent OR server_name IS NOT NULL
          OR database_name <> tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS THEN NULL
        WHEN schema_name IS NOT NULL THEN (
            SELECT o.object_id FROM objects o JOIN __sys_schemas s ON s.schema_id = o.schema_id
            WHERE o.name = n.name COLLATE SQL_Latin1_General_CP1_CI_AS
              AND s.name = n.schema_name COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)
        ELSE (
            SELECT o.object_id FROM objects o
            WHERE o.name = n.name COLLATE SQL_Latin1_General_CP1_CI_AS AND o.schema_id IN (n.schema_id, 1)
            ORDER BY o.schema_id <> n.schema_id LIMIT 1)
        END AS referenced_id
    FROM named n
)
SELECT d.object_id AS referencing_id, 0 AS referencing_minor_id, 1 AS referencing_class,
       'OBJECT_OR_COLUMN' AS referencing_class_desc, 1 AS is_schema_bound_reference, 1 AS referenced_class,
       'OBJECT_OR_COLUMN' AS referenced_class_desc, NULL AS referenced_server_name, NULL AS referenced_database_name,
       s.name AS referenced_schema_name, o.name AS referenced_entity_name, d.referenced_id AS referenced_id,
       d.column_id AS referenced_minor_id, 0 AS is_caller_dependent, 0 AS is_ambiguous
FROM __sys_module_dependencies d
JOIN objects o ON o.object_id = d.referenced_id
JOIN __sys_schemas s ON s.schema_id = o.schema_id
UNION ALL
SELECT id, minor_id, 1, 'OBJECT_OR_COLUMN', bound, class, CASE class WHEN 6 THEN 'TYPE' ELSE 'OBJECT_OR_COLUMN' END,
       server_name, database_name, schema_name, name, referenced_id, 0, caller_dependent, ambiguous
FROM found
WHERE class <> 0
  AND NOT (caller_dependent AND substr(LOWER(name), 1, 3) IN ('sp_', 'xp_')
           AND NOT EXISTS (SELECT 1 FROM objects o WHERE o.name = found.name COLLATE SQL_Latin1_General_CP1_CI_AS))
UNION ALL
SELECT n.id, n.minor_id, 1, 'OBJECT_OR_COLUMN', 1, 1, 'OBJECT_OR_COLUMN', NULL, NULL, s.name, t.name, t.object_id, c.column_id, 0, 0
FROM named n
JOIN __sys_tables t ON t.object_id = n.table_id
JOIN __sys_schemas s ON s.schema_id = t.schema_id
JOIN __sys_columns c ON c.object_id = t.object_id AND c.name = n.name COLLATE SQL_Latin1_General_CP1_CI_AS
WHERE n.class = 0;

DROP VIEW IF EXISTS __view_sys_data_spaces;
CREATE VIEW __view_sys_data_spaces AS
SELECT data_space_id, name, type, type_desc, is_default, 0 AS is_system FROM __view_sys_filegroups
UNION ALL
SELECT data_space_id, name, type, type_desc, 0, 0 FROM __view_sys_partition_schemes;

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
       CASE WHEN type = 'R' THEN 0 ELSE 1 END AS islogin,
       CASE WHEN type = 'R' THEN 1 ELSE 0 END AS issqlrole,
       CASE WHEN type = 'S' THEN 1 ELSE 0 END AS issqluser,
       0 AS altuid, CAST(NULL AS BLOB) AS password,
       principal_id AS gid, '' AS environ,
       1 AS hasdbaccess, 0 AS isntname, 0 AS isntgroup, 0 AS isntuser,
       0 AS isaliased, 0 AS isapprole
FROM __sys_principals;

DROP VIEW IF EXISTS __view_sys_syslogins;
CREATE VIEW __view_sys_syslogins AS
SELECT *, CAST(NULL AS INTEGER) AS "##MS_ServerStateReader##", CAST(NULL AS INTEGER) AS "##MS_ServerStateManager##", CAST(NULL AS INTEGER) AS "##MS_DefinitionReader##", CAST(NULL AS INTEGER) AS "##MS_DatabaseConnector##", CAST(NULL AS INTEGER) AS "##MS_DatabaseManager##", CAST(NULL AS INTEGER) AS "##MS_LoginManager##", CAST(NULL AS INTEGER) AS "##MS_SecurityDefinitionReader##", CAST(NULL AS INTEGER) AS "##MS_PermissionDefinitionReader##", CAST(NULL AS INTEGER) AS "##MS_ServerSecurityStateReader##", CAST(NULL AS INTEGER) AS "##MS_ServerPermissionStateReader##"
FROM (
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
       name AS loginname,
       create_date AS accdate, 0 AS totcpu, 0 AS totio, 0 AS spacelimit,
       0 AS timelimit, 0 AS resultlimit, CAST(NULL AS TEXT) AS password,
       0 AS denylogin, 1 AS hasaccess, 0 AS isntname, 0 AS isntgroup, 0 AS isntuser
FROM __sys_syslogins_cache
);

DROP VIEW IF EXISTS __view_sys_sysmembers;
CREATE VIEW __view_sys_sysmembers AS
SELECT role_principal_id AS groupuid, member_principal_id AS memberuid
FROM __sys_role_members;

DROP VIEW IF EXISTS __view_sys_server_permissions;
CREATE VIEW __view_sys_server_permissions AS
SELECT 100 AS class, 'SERVER' AS class_desc, 0 AS major_id, 0 AS minor_id,
       CAST(json_extract(j.value, '$.grantee_principal_id') AS INTEGER) AS grantee_principal_id,
       1 AS grantor_principal_id,
       CAST(json_extract(j.value, '$.type') AS TEXT) AS type,
       CAST(json_extract(j.value, '$.permission_name') AS TEXT) AS permission_name,
       CAST(json_extract(j.value, '$.state') AS TEXT) AS state,
       CAST(json_extract(j.value, '$.state_desc') AS TEXT) AS state_desc
FROM json_each(tsql_server_permissions_json()) j;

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
SELECT object_id, name, parameter_id, system_type_id, COALESCE(user_type_id, system_type_id) AS user_type_id,
       max_length, precision, scale, is_output, 0 AS is_cursor_ref,
       has_default_value, 0 AS is_xml_document, NULL AS default_value,
       0 AS xml_collection_id, is_readonly, 1 AS is_nullable,
       NULL AS encryption_type, NULL AS encryption_type_desc,
       NULL AS encryption_algorithm_name, NULL AS column_encryption_key_id,
       NULL AS column_encryption_key_database_name
FROM __sys_parameters
WHERE tsql_can_see_object(object_id) = 1;

-- What the user sees. The names above have only the objects of the user.
DROP VIEW IF EXISTS __view_sys_system_objects;
CREATE VIEW __view_sys_system_objects AS
SELECT o.name AS name, o.object_id AS object_id, CAST(NULL AS INTEGER) AS principal_id, o.schema_id AS schema_id,
       o.parent_object_id AS parent_object_id, (substr(o.type || ' ', 1, 2) COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
       CASE o.type WHEN 'V' THEN 'VIEW' WHEN 'P' THEN 'SQL_STORED_PROCEDURE' WHEN 'X' THEN 'EXTENDED_STORED_PROCEDURE'
           WHEN 'FN' THEN 'SQL_SCALAR_FUNCTION' WHEN 'IF' THEN 'SQL_INLINE_TABLE_VALUED_FUNCTION'
           WHEN 'TF' THEN 'SQL_TABLE_VALUED_FUNCTION' WHEN 'U' THEN 'USER_TABLE' WHEN 'S' THEN 'SYSTEM_TABLE'
           WHEN 'IT' THEN 'INTERNAL_TABLE' WHEN 'SQ' THEN 'SERVICE_QUEUE' WHEN 'AF' THEN 'AGGREGATE_FUNCTION'
           WHEN 'FS' THEN 'CLR_SCALAR_FUNCTION' WHEN 'PC' THEN 'CLR_STORED_PROCEDURE' END AS type_desc,
       '2022-10-08 06:32:00.000' AS create_date, '2022-10-08 06:32:00.000' AS modify_date,
       1 AS is_ms_shipped, 0 AS is_published, 0 AS is_schema_published
FROM tsql_system_objects o WHERE o.in_database = 0;

DROP VIEW IF EXISTS __view_sys_shown_objects;
CREATE VIEW __view_sys_shown_objects AS
SELECT * FROM __view_sys_objects
WHERE name NOT LIKE '__pql_df_bind_%' AND name NOT LIKE '__pql_rl_bind_%' AND tsql_can_see_object(object_id) = 1
UNION ALL
SELECT o.name AS name, o.object_id AS object_id, CAST(NULL AS INTEGER) AS principal_id, o.schema_id AS schema_id,
       o.parent_object_id AS parent_object_id, (substr(o.type || ' ', 1, 2) COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
       CASE o.type WHEN 'V' THEN 'VIEW' WHEN 'P' THEN 'SQL_STORED_PROCEDURE' WHEN 'X' THEN 'EXTENDED_STORED_PROCEDURE'
           WHEN 'FN' THEN 'SQL_SCALAR_FUNCTION' WHEN 'IF' THEN 'SQL_INLINE_TABLE_VALUED_FUNCTION'
           WHEN 'TF' THEN 'SQL_TABLE_VALUED_FUNCTION' WHEN 'U' THEN 'USER_TABLE' WHEN 'S' THEN 'SYSTEM_TABLE'
           WHEN 'IT' THEN 'INTERNAL_TABLE' WHEN 'SQ' THEN 'SERVICE_QUEUE' WHEN 'AF' THEN 'AGGREGATE_FUNCTION'
           WHEN 'FS' THEN 'CLR_SCALAR_FUNCTION' WHEN 'PC' THEN 'CLR_STORED_PROCEDURE' END AS type_desc,
       '2022-10-08 06:32:00.000' AS create_date, '2022-10-08 06:32:00.000' AS modify_date,
       1 AS is_ms_shipped, 0 AS is_published, 0 AS is_schema_published
FROM tsql_system_objects o WHERE o.in_database = 1 AND tsql_can_see_object(o.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_all_objects;
CREATE VIEW __view_sys_all_objects AS
SELECT * FROM __view_sys_objects
WHERE name NOT LIKE '__pql_df_bind_%' AND name NOT LIKE '__pql_rl_bind_%' AND tsql_can_see_object(object_id) = 1
UNION ALL
SELECT o.name AS name, o.object_id AS object_id, CAST(NULL AS INTEGER) AS principal_id, o.schema_id AS schema_id,
       o.parent_object_id AS parent_object_id, (substr(o.type || ' ', 1, 2) COLLATE SQL_Latin1_General_CP1_CI_AS) AS type,
       CASE o.type WHEN 'V' THEN 'VIEW' WHEN 'P' THEN 'SQL_STORED_PROCEDURE' WHEN 'X' THEN 'EXTENDED_STORED_PROCEDURE'
           WHEN 'FN' THEN 'SQL_SCALAR_FUNCTION' WHEN 'IF' THEN 'SQL_INLINE_TABLE_VALUED_FUNCTION'
           WHEN 'TF' THEN 'SQL_TABLE_VALUED_FUNCTION' WHEN 'U' THEN 'USER_TABLE' WHEN 'S' THEN 'SYSTEM_TABLE'
           WHEN 'IT' THEN 'INTERNAL_TABLE' WHEN 'SQ' THEN 'SERVICE_QUEUE' WHEN 'AF' THEN 'AGGREGATE_FUNCTION'
           WHEN 'FS' THEN 'CLR_SCALAR_FUNCTION' WHEN 'PC' THEN 'CLR_STORED_PROCEDURE' END AS type_desc,
       '2022-10-08 06:32:00.000' AS create_date, '2022-10-08 06:32:00.000' AS modify_date,
       1 AS is_ms_shipped, 0 AS is_published, 0 AS is_schema_published
FROM tsql_system_objects o WHERE o.in_database = 0 OR tsql_can_see_object(o.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_shown_columns;
CREATE VIEW __view_sys_shown_columns AS
SELECT * FROM __view_sys_columns WHERE tsql_can_see_object(object_id) = 1
UNION ALL
SELECT c.object_id, c.name, c.column_id, c.system_type_id, c.user_type_id, c.max_length, c.precision, c.scale,
       c.collation_name, c.is_nullable, c.is_ansi_padded, 0, c.is_identity, c.is_computed, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
       'NOT_APPLICABLE', NULL, NULL, NULL, NULL, NULL, 0, 0, NULL, NULL, 0, NULL, NULL, 0, NULL, NULL, NULL
FROM tsql_system_columns c WHERE c.in_database = 1 AND tsql_can_see_object(c.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_all_columns;
CREATE VIEW __view_sys_all_columns AS
SELECT * FROM __view_sys_columns WHERE tsql_can_see_object(object_id) = 1
UNION ALL
SELECT c.object_id, c.name, c.column_id, c.system_type_id, c.user_type_id, c.max_length, c.precision, c.scale,
       c.collation_name, c.is_nullable, c.is_ansi_padded, 0, c.is_identity, c.is_computed, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
       'NOT_APPLICABLE', NULL, NULL, NULL, NULL, NULL, 0, 0, NULL, NULL, 0, NULL, NULL, 0, NULL, NULL, NULL
FROM tsql_system_columns c WHERE c.in_database = 0 OR tsql_can_see_object(c.object_id) = 1;

DROP VIEW IF EXISTS __view_sys_system_columns;
CREATE VIEW __view_sys_system_columns AS
SELECT * FROM __view_sys_columns WHERE 0
UNION ALL
SELECT c.object_id, c.name, c.column_id, c.system_type_id, c.user_type_id, c.max_length, c.precision, c.scale,
       c.collation_name, c.is_nullable, c.is_ansi_padded, 0, c.is_identity, c.is_computed, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
       'NOT_APPLICABLE', NULL, NULL, NULL, NULL, NULL, 0, 0, NULL, NULL, 0, NULL, NULL, 0, NULL, NULL, NULL
FROM tsql_system_columns c WHERE c.in_database = 0;

DROP VIEW IF EXISTS __view_sys_spt_values;
CREATE VIEW __view_sys_spt_values AS
SELECT v.name COLLATE SQL_Latin1_General_CP1_CI_AS AS name, v.number AS number, substr(v.type || '  ', 1, 3) COLLATE SQL_Latin1_General_CP1_CI_AS AS type,
       v.low AS low, v.high AS high, v.status AS status
FROM tsql_spt_values v;

DROP VIEW IF EXISTS __view_sys_system_views;
CREATE VIEW __view_sys_system_views AS
SELECT o.name AS name, o.object_id AS object_id, o.schema_id AS schema_id, 0 AS parent_object_id, NULL AS principal_id,
       o.type AS type, o.type_desc AS type_desc, o.create_date AS create_date, o.modify_date AS modify_date,
       1 AS is_ms_shipped, 0 AS is_published, 0 AS is_schema_published, 0 AS is_replicated, 0 AS has_replication_filter,
       0 AS has_opaque_metadata, 0 AS has_unchecked_assembly_data, 0 AS with_check_option, 0 AS is_date_correlation_view,
       0 AS is_tracked_by_cdc, 0 AS has_snapshot, 0 AS ledger_view_type, 'NON_LEDGER_VIEW' AS ledger_view_type_desc,
       0 AS is_dropped_ledger_view
FROM __view_sys_system_objects o WHERE o.type = 'V ';

DROP VIEW IF EXISTS __view_sys_all_views;
CREATE VIEW __view_sys_all_views AS
SELECT * FROM __view_sys_views
UNION ALL
SELECT * FROM __view_sys_system_views;

DROP VIEW IF EXISTS __view_sys_system_sql_modules;
CREATE VIEW __view_sys_system_sql_modules AS
SELECT *, 0 AS "inline_type", 0 AS "is_inlineable"
FROM (
SELECT object_id, definition, 1 AS uses_ansi_nulls, 1 AS uses_quoted_identifier,
       1 AS is_schema_bound, 1 AS uses_database_collation, 0 AS is_recompiled,
       0 AS null_on_null_input, CAST(NULL AS INTEGER) AS execute_as_principal_id,
       0 AS uses_native_compilation
FROM __sys_modules
WHERE object_id < 0
);

DROP VIEW IF EXISTS __view_sys_xml_schema_collections;
CREATE VIEW __view_sys_xml_schema_collections AS
SELECT 1 AS xml_collection_id, 4 AS schema_id, 1 AS principal_id, 'sys' AS name,
       '2022-01-01 00:00:00.000' AS create_date, '2022-01-01 00:00:00.000' AS modify_date;

DROP VIEW IF EXISTS __view_sys_dm_tran_locks;
CREATE VIEW __view_sys_dm_tran_locks AS
SELECT CASE l.value ->> 1 WHEN 1 THEN 'KEY' ELSE 'OBJECT' END AS resource_type, '' AS resource_subtype,
       COALESCE((SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = l.value ->> 2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1) AS resource_database_id, l.value ->> 4 AS resource_description,
       CASE l.value ->> 1 WHEN 1 THEN (4000000 + (l.value ->> 3) * 10 + EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = l.value ->> 3 AND i.index_id = 1)) ELSE l.value ->> 3 END AS resource_associated_entity_id,
       0 AS resource_lock_partition, l.value ->> 5 AS request_mode, 'LOCK' AS request_type, l.value ->> 6 AS request_status,
       1 AS request_reference_count, 0 AS request_lifetime, l.value ->> 0 AS request_session_id, 0 AS request_exec_context_id,
       0 AS request_request_id, 'TRANSACTION' AS request_owner_type,
       (SELECT s.value ->> 'transaction' FROM json_each(tsql_sessions()) s WHERE s.value ->> 'id' = l.value ->> 0) AS request_owner_id,
       '00000000-0000-0000-0000-000000000000' AS request_owner_guid,
       '0x' || printf('%016X', l.value ->> 0) || ':1:1' AS request_owner_lockspace_id,
       CAST(printf('%08d', l.key) AS BLOB) AS lock_owner_address
FROM json_each(tsql_locks()) l;

DROP VIEW IF EXISTS __view_sys_dm_os_sys_info;
CREATE VIEW __view_sys_dm_os_sys_info AS
SELECT 0 AS cpu_ticks, 0 AS ms_ticks, 4 AS cpu_count, 1 AS hyperthread_ratio,
       8388608 AS physical_memory_kb, 8388608 AS virtual_memory_kb,
       1048576 AS committed_kb, 8388608 AS committed_target_kb, 8388608 AS visible_target_kb,
       2097152 AS stack_size_in_bytes, 4 AS os_quantum, 0 AS os_error_mode,
       32 AS os_priority_class, 4 AS max_workers_count, 1 AS scheduler_count,
       1 AS scheduler_total_count, 0 AS deadlock_monitor_serial_number,
       0 AS sqlserver_start_time_ms_ticks, CURRENT_TIMESTAMP AS sqlserver_start_time,
       2 AS affinity_type, 'AUTO' AS affinity_type_desc,
       0 AS process_kernel_time_ms, 0 AS process_user_time_ms,
       0 AS time_source, 'QUERY_PERFORMANCE_COUNTER' AS time_source_desc,
       0 AS virtual_machine_type, 'NONE' AS virtual_machine_type_desc,
       0 AS softnuma_configuration, 'OFF' AS softnuma_configuration_desc,
       CAST(NULL AS TEXT) AS process_physical_affinity,
       1 AS sql_memory_model, 'CONVENTIONAL' AS sql_memory_model_desc,
       1 AS socket_count, 4 AS cores_per_socket, 1 AS numa_node_count,
       0 AS container_type, 'NONE' AS container_type_desc;

DROP VIEW IF EXISTS __view_sys_dm_os_host_info;
CREATE VIEW __view_sys_dm_os_host_info AS
SELECT 'Linux' AS host_platform,
       '' AS host_distribution,
       '' AS host_release,
       '' AS host_service_pack_level,
       CAST(NULL AS INTEGER) AS host_sku,
       0 AS os_language_version,
       'X64' AS host_architecture;

DROP VIEW IF EXISTS __view_sys_dm_db_partition_stats;
CREATE VIEW __view_sys_dm_db_partition_stats AS
SELECT p.partition_id AS partition_id, p.object_id AS object_id, p.index_id AS index_id,
       p.partition_number AS partition_number, COALESCE(ts.page_count, 1) AS in_row_data_page_count,
       COALESCE(ts.page_count, 1) AS in_row_used_page_count,
       COALESCE(ts.page_count, 1) AS in_row_reserved_page_count, 0 AS lob_used_page_count,
       0 AS lob_reserved_page_count, 0 AS row_overflow_used_page_count, 0 AS row_overflow_reserved_page_count,
       COALESCE(ts.page_count, 1) AS used_page_count, COALESCE(ts.page_count, 1) AS reserved_page_count,
       p.rows AS row_count
FROM __view_sys_partitions p
LEFT JOIN __sys_table_stats ts ON ts.object_id = p.object_id;

DROP VIEW IF EXISTS __view_sys_dm_hadr_database_replica_states;
CREATE VIEW __view_sys_dm_hadr_database_replica_states AS
SELECT *, '00000000-0000-0000-0000-000000000000' AS "group_id", '00000000-0000-0000-0000-000000000000' AS "replica_id", '00000000-0000-0000-0000-000000000000' AS "group_database_id", CAST(NULL AS INTEGER) AS "is_commit_participant", CAST(NULL AS INTEGER) AS "database_state", CAST(NULL AS TEXT) AS "database_state_desc", CAST(NULL AS INTEGER) AS "is_suspended", CAST(NULL AS INTEGER) AS "suspend_reason", CAST(NULL AS TEXT) AS "suspend_reason_desc", CAST(NULL AS TEXT) AS "recovery_lsn", CAST(NULL AS TEXT) AS "truncation_lsn", CAST(NULL AS TEXT) AS "last_sent_lsn", CAST(NULL AS TEXT) AS "last_sent_time", CAST(NULL AS TEXT) AS "last_received_lsn", CAST(NULL AS TEXT) AS "last_received_time", CAST(NULL AS TEXT) AS "last_hardened_lsn", CAST(NULL AS TEXT) AS "last_hardened_time", CAST(NULL AS TEXT) AS "last_redone_lsn", CAST(NULL AS TEXT) AS "last_redone_time", CAST(NULL AS INTEGER) AS "log_send_queue_size", CAST(NULL AS INTEGER) AS "log_send_rate", CAST(NULL AS INTEGER) AS "redo_queue_size", CAST(NULL AS INTEGER) AS "redo_rate", CAST(NULL AS INTEGER) AS "filestream_send_rate", CAST(NULL AS TEXT) AS "end_of_log_lsn", CAST(NULL AS TEXT) AS "last_commit_lsn", CAST(NULL AS TEXT) AS "last_commit_time", CAST(NULL AS INTEGER) AS "low_water_mark_for_ghosts", CAST(NULL AS INTEGER) AS "secondary_lag_seconds", CAST(NULL AS TEXT) AS "quorum_commit_lsn", CAST(NULL AS TEXT) AS "quorum_commit_time", CAST(NULL AS INTEGER) AS "is_internal"
FROM (
SELECT database_id, is_local, synchronization_state, synchronization_state_desc,
       synchronization_health, synchronization_health_desc, is_primary_replica
FROM __sys_dm_hadr_replica_states_cache
);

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
SELECT TABLE_CATALOG, TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, ORDINAL_POSITION, COLUMN_DEFAULT, IS_NULLABLE, DATA_TYPE, CHARACTER_MAXIMUM_LENGTH, CHARACTER_OCTET_LENGTH, NUMERIC_PRECISION, NUMERIC_PRECISION_RADIX, NUMERIC_SCALE, DATETIME_PRECISION, CHARACTER_SET_CATALOG, CHARACTER_SET_SCHEMA, CHARACTER_SET_NAME, COLLATION_CATALOG, COLLATION_SCHEMA, COLLATION_NAME, DOMAIN_CATALOG, DOMAIN_SCHEMA, DOMAIN_NAME
FROM __view_column_types WHERE object_type IN ('IF', 'TF');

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
    CASE seq.system_type_id WHEN 56 THEN 'int' WHEN 52 THEN 'smallint' WHEN 48 THEN 'tinyint'
        WHEN 106 THEN 'decimal' WHEN 108 THEN 'numeric' ELSE 'bigint' END AS DATA_TYPE,
    seq.precision AS NUMERIC_PRECISION,
    10 AS NUMERIC_PRECISION_RADIX,
    0 AS NUMERIC_SCALE,
    tsql_variant_pack(seq.spec, coalesce(seq.start_value, seq.current_value)) AS START_VALUE,
    tsql_variant_pack(seq.spec, seq.min_value) AS MINIMUM_VALUE,
    tsql_variant_pack(seq.spec, seq.max_value) AS MAXIMUM_VALUE,
    tsql_variant_pack(seq.spec, seq.increment_by) AS INCREMENT,
    seq.is_cycling AS CYCLE_OPTION,
    COALESCE(at.name, CASE seq.system_type_id WHEN 56 THEN 'int' WHEN 52 THEN 'smallint' WHEN 48 THEN 'tinyint'
        WHEN 106 THEN 'decimal' WHEN 108 THEN 'numeric' ELSE 'bigint' END) AS DECLARED_DATA_TYPE,
    seq.precision AS DECLARED_NUMERIC_PRECISION,
    0 AS DECLARED_NUMERIC_SCALE
FROM (SELECT *, CASE system_type_id WHEN 48 THEN 'TINYINT' WHEN 52 THEN 'SMALLINT' WHEN 56 THEN 'INT' WHEN 106 THEN 'DECIMAL(' || precision || ',0)' WHEN 108 THEN 'NUMERIC(' || precision || ',0)' ELSE 'BIGINT' END AS spec FROM __sys_sequences) seq
JOIN __sys_schemas s ON s.schema_id = seq.schema_id
LEFT JOIN __sys_alias_types at ON at.user_type_id = seq.user_type_id
WHERE tsql_can_see_object(seq.object_id) = 1;

DROP VIEW IF EXISTS __view_info_column_domain_usage;
CREATE VIEW __view_info_column_domain_usage AS
SELECT
    tsql_db_name() AS DOMAIN_CATALOG,
    sd.name AS DOMAIN_SCHEMA,
    d.name AS DOMAIN_NAME,
    tsql_db_name() AS TABLE_CATALOG,
    st.name AS TABLE_SCHEMA,
    t.name AS TABLE_NAME,
    c.name AS COLUMN_NAME
FROM __sys_columns c
JOIN __sys_alias_types d ON d.user_type_id = c.user_type_id
JOIN __sys_schemas sd ON sd.schema_id = d.schema_id
JOIN (SELECT object_id, schema_id, name FROM __sys_tables
      UNION ALL SELECT object_id, schema_id, name FROM __sys_modules) t ON t.object_id = c.object_id
JOIN __sys_schemas st ON st.schema_id = t.schema_id;

DROP VIEW IF EXISTS __view_sys_asymmetric_keys;
CREATE VIEW __view_sys_asymmetric_keys AS
SELECT *, CAST(NULL AS BLOB) AS "sid", CAST(NULL AS TEXT) AS "string_sid", CAST(NULL AS TEXT) AS "attested_by", CAST(NULL AS TEXT) AS "provider_type", CAST(NULL AS TEXT) AS "cryptographic_provider_guid", NULL AS "cryptographic_provider_algid"
FROM (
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
FROM __sys_asymmetric_keys
);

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
SELECT *, CAST(NULL AS INTEGER) AS "is_hypothetical", CAST(NULL AS INTEGER) AS "is_ignored_in_optimization", CAST(NULL AS INTEGER) AS "allow_row_locks", CAST(NULL AS INTEGER) AS "allow_page_locks", CAST(NULL AS INTEGER) AS "has_filter", CAST(NULL AS TEXT) AS "filter_definition", CAST(NULL AS INTEGER) AS "auto_created"
FROM (
SELECT object_id, name, index_id, 7 AS type, 'NONCLUSTERED HASH' AS type_desc,
       is_unique, 1 AS data_space_id, 0 AS ignore_dup_key,
       is_primary_key, is_unique_constraint, 0 AS fill_factor,
       0 AS is_padded, is_disabled, 1024 AS bucket_count
FROM __sys_indexes WHERE 0 = 1
);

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
SELECT *, CAST(NULL AS INTEGER) AS "scope_object_id"
FROM (
SELECT 0 AS plan_guide_id, '' AS name, CAST(NULL AS TEXT) AS create_date,
       CAST(NULL AS TEXT) AS modify_date, 0 AS is_disabled, '' AS query_text,
       0 AS scope_type, '' AS scope_type_desc, 0 AS scope_type_id,
       '' AS scope_batch, '' AS parameters, '' AS hints
WHERE 0 = 1
);

DROP VIEW IF EXISTS __view_sys_spatial_reference_systems;
CREATE VIEW __view_sys_spatial_reference_systems AS
SELECT spatial_reference_id, authority_name, authorized_spatial_reference_id, well_known_text, unit_of_measure,
       unit_conversion_factor
FROM tsql_spatial_reference_systems;

DROP VIEW IF EXISTS __view_sys_spatial_indexes;
CREATE VIEW __view_sys_spatial_indexes AS
SELECT *, CAST(NULL AS INTEGER) AS "ignore_dup_key", CAST(NULL AS INTEGER) AS "is_primary_key", CAST(NULL AS INTEGER) AS "is_unique_constraint", 0 AS "fill_factor", CAST(NULL AS INTEGER) AS "is_padded", CAST(NULL AS INTEGER) AS "is_disabled", CAST(NULL AS INTEGER) AS "is_hypothetical", CAST(NULL AS INTEGER) AS "is_ignored_in_optimization", CAST(NULL AS INTEGER) AS "allow_row_locks", CAST(NULL AS INTEGER) AS "allow_page_locks", 0 AS "has_filter", CAST(NULL AS TEXT) AS "filter_definition", CAST(NULL AS INTEGER) AS "auto_created"
FROM (
SELECT object_id, name, index_id, 4 AS type, 'SPATIAL' AS type_desc,
       0 AS is_unique, 1 AS data_space_id, 2 AS spatial_index_type,
       'GEOMETRY_GRID' AS spatial_index_type_desc, 'GEOMETRY_GRID' AS tessellation_scheme
FROM __sys_indexes
WHERE kind = 4
);

DROP VIEW IF EXISTS __view_sys_spatial_index_tessellations;
CREATE VIEW __view_sys_spatial_index_tessellations AS
SELECT *, CAST(NULL AS INTEGER) AS "level_1_grid", CAST(NULL AS TEXT) AS "level_1_grid_desc", CAST(NULL AS INTEGER) AS "level_2_grid", CAST(NULL AS TEXT) AS "level_2_grid_desc", CAST(NULL AS INTEGER) AS "level_3_grid", CAST(NULL AS TEXT) AS "level_3_grid_desc", CAST(NULL AS INTEGER) AS "level_4_grid", CAST(NULL AS TEXT) AS "level_4_grid_desc"
FROM (
SELECT object_id, index_id, 'GEOMETRY_GRID' AS tessellation_scheme,
       0.0 AS bounding_box_xmin, 0.0 AS bounding_box_ymin,
       100.0 AS bounding_box_xmax, 100.0 AS bounding_box_ymax,
       16 AS cells_per_object
FROM __sys_indexes
WHERE kind = 4
);

DROP VIEW IF EXISTS __view_sys_xml_indexes;
CREATE VIEW __view_sys_xml_indexes AS
SELECT object_id, name, index_id, 3 AS type, 'XML' AS type_desc,
       is_unique, 1 AS data_space_id, 0 AS ignore_dup_key, 0 AS is_primary_key, 0 AS is_unique_constraint,
       0 AS fill_factor, 0 AS is_padded, is_disabled, 0 AS is_hypothetical, 0 AS is_ignored_in_optimization,
       1 AS allow_row_locks, 1 AS allow_page_locks, using_xml_index AS using_xml_index_id,
       xml_index_purpose AS secondary_type,
       CASE xml_index_purpose WHEN 'P' THEN 'PATH' WHEN 'V' THEN 'VALUE' WHEN 'R' THEN 'PROPERTY' END AS secondary_type_desc,
       0 AS has_filter, CAST(NULL AS TEXT) AS filter_definition,
       using_xml_index IS NOT NULL AS xml_index_type,
       CASE WHEN using_xml_index IS NULL THEN 'PRIMARY_XML' ELSE 'SECONDARY_XML' END AS xml_index_type_description,
       CAST(NULL AS INTEGER) AS path_id, 0 AS auto_created
FROM __sys_indexes WHERE kind = 3;

DROP VIEW IF EXISTS __view_sys_syscolumns;
CREATE VIEW __view_sys_syscolumns AS
SELECT *, CAST(NULL AS INTEGER) AS "bitpos", CAST(NULL AS INTEGER) AS "reserved"
FROM (
SELECT c.name AS name, c.object_id AS id, c.system_type_id AS xtype,
       0 AS typestat, c.user_type_id AS xusertype, c.max_length AS length,
       c.precision AS xprec, c.scale AS xscale, c.column_id AS colid,
       0 AS xoffset, 0 AS colstat, 0 AS cdefault, 0 AS domain,
       c.column_id AS colorder, c.is_nullable AS isnullable,
       0 AS number, CAST(NULL AS BLOB) AS autoval, 0 AS offset,
       0 AS collationid, 0 AS language, 0 AS status,
       c.system_type_id AS type, CASE WHEN c.user_type_id = 256 THEN 18 WHEN c.user_type_id > 256 THEN c.user_type_id ELSE
            CASE c.system_type_id WHEN 34 THEN 20 WHEN 35 THEN 19 WHEN 48 THEN 5 WHEN 52 THEN 6 WHEN 56 THEN 7 WHEN 58 THEN 22 WHEN 59 THEN 23
            WHEN 60 THEN 11 WHEN 61 THEN 12 WHEN 62 THEN 8 WHEN 104 THEN 16 WHEN 106 THEN 24 WHEN 108 THEN 10 WHEN 122 THEN 21
            WHEN 165 THEN 4 WHEN 167 THEN 2 WHEN 173 THEN 3 WHEN 175 THEN 1 WHEN 189 THEN 80 ELSE 0 END END AS usertype,
       CAST(NULL AS TEXT) AS printfmt, c.precision AS prec, c.scale AS scale,
       c.is_computed AS iscomputed, 0 AS isoutparam,
       c.collation_name AS collation,
       CAST(NULL AS INTEGER) AS tdscollation
FROM __view_sys_shown_columns c
);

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
       0 AS used, tsql_table_rows(t.object_id, NULL) AS rowcnt, 0 AS rowmodctr, CAST(NULL AS TEXT) AS name,
       CAST(NULL AS BLOB) AS first, 0 AS root, 0 AS distribution,
       0 AS reserved3, 0 AS reserved4, 0 AS xmaxlen, 0 AS maxirow,
       0 AS OrigFillFactor, 0 AS StatVersion, 0 AS reserved2,
       CAST(NULL AS BLOB) AS FirstIAM, 0 AS impid, 0 AS lockflags,
       0 AS pgmodctr, CAST(NULL AS BLOB) AS keys,
       CAST(NULL AS BLOB) AS statblob, 0 AS maxlen, tsql_table_rows(t.object_id, NULL) AS rows
FROM __sys_tables t
WHERE NOT EXISTS (
    SELECT 1 FROM __sys_indexes i WHERE i.object_id = t.object_id AND i.index_id = 1
)
UNION ALL
SELECT object_id AS id, 0 AS status, index_id AS indid, 0 AS minlen,
       1 AS keycnt, 1 AS groupid, 0 AS dpages, 0 AS reserved,
       0 AS used, tsql_table_rows(object_id, filter_definition) AS rowcnt, 0 AS rowmodctr, name,
       CAST(NULL AS BLOB) AS first, 0 AS root, 0 AS distribution,
       0 AS reserved3, 0 AS reserved4, 0 AS xmaxlen, 0 AS maxirow,
       0 AS OrigFillFactor, 0 AS StatVersion, 0 AS reserved2,
       CAST(NULL AS BLOB) AS FirstIAM, 0 AS impid, 0 AS lockflags,
       0 AS pgmodctr, CAST(NULL AS BLOB) AS keys,
       CAST(NULL AS BLOB) AS statblob, 0 AS maxlen, tsql_table_rows(object_id, filter_definition) AS rows
FROM __sys_indexes;

DROP VIEW IF EXISTS __view_sys_systypes;
CREATE VIEW __view_sys_systypes AS
SELECT name, system_type_id AS xtype, CASE WHEN is_nullable = 1 THEN 0 ELSE 1 END AS status,
       user_type_id AS xusertype, max_length AS length, precision AS xprec,
       scale AS xscale, 0 AS tdefault, 0 AS domain, 4 AS uid,
       CASE WHEN user_type_id = 256 THEN 18 WHEN user_type_id > 256 THEN user_type_id ELSE
            CASE system_type_id WHEN 34 THEN 20 WHEN 35 THEN 19 WHEN 48 THEN 5 WHEN 52 THEN 6 WHEN 56 THEN 7 WHEN 58 THEN 22 WHEN 59 THEN 23
            WHEN 60 THEN 11 WHEN 61 THEN 12 WHEN 62 THEN 8 WHEN 104 THEN 16 WHEN 106 THEN 24 WHEN 108 THEN 10 WHEN 122 THEN 21
            WHEN 165 THEN 4 WHEN 167 THEN 2 WHEN 173 THEN 3 WHEN 175 THEN 1 WHEN 189 THEN 80 ELSE 0 END END AS usertype, is_nullable AS allownulls, system_type_id AS type,
       0 AS reserved,
       CASE WHEN system_type_id IN (167, 175, 231, 239, 35, 99) THEN 'SQL_Latin1_General_CP1_CI_AS' ELSE NULL END AS collation,
       0 AS variable, 0 AS prec, scale AS scale,
       CAST(NULL AS TEXT) AS printfmt, 0 AS collationid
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
SELECT *, CAST(NULL AS TEXT) AS "resource_id", CAST(NULL AS TEXT) AS "resource_group_id", CAST(NULL AS INTEGER) AS "version", CAST(NULL AS INTEGER) AS "basic_features", CAST(NULL AS INTEGER) AS "dtc_support", CAST(NULL AS INTEGER) AS "db_failover", CAST(NULL AS INTEGER) AS "is_distributed", CAST(NULL AS INTEGER) AS "cluster_type", CAST(NULL AS TEXT) AS "cluster_type_desc", CAST(NULL AS INTEGER) AS "required_synchronized_secondaries_to_commit", CAST(NULL AS INTEGER) AS "sequence_number", CAST(NULL AS INTEGER) AS "is_contained"
FROM (
SELECT CAST(NULL AS BLOB) AS group_id, CAST(NULL AS TEXT) AS name,
       0 AS failure_condition_level, 30000 AS health_check_timeout,
       2 AS automated_backup_preference, 'SECONDARY' AS automated_backup_preference_desc
WHERE 0 = 1
);

DROP VIEW IF EXISTS __view_sys_availability_replicas;
CREATE VIEW __view_sys_availability_replicas AS
SELECT *, CAST(NULL AS BLOB) AS "owner_sid", CAST(NULL AS TEXT) AS "endpoint_url", CAST(NULL AS INTEGER) AS "session_timeout", CAST(NULL AS INTEGER) AS "primary_role_allow_connections", CAST(NULL AS TEXT) AS "primary_role_allow_connections_desc", CAST(NULL AS INTEGER) AS "secondary_role_allow_connections", CAST(NULL AS TEXT) AS "secondary_role_allow_connections_desc", CAST(NULL AS TEXT) AS "create_date", CAST(NULL AS TEXT) AS "modify_date", CAST(NULL AS INTEGER) AS "backup_priority", CAST(NULL AS TEXT) AS "read_only_routing_url", CAST(NULL AS INTEGER) AS "seeding_mode", CAST(NULL AS TEXT) AS "seeding_mode_desc", CAST(NULL AS TEXT) AS "read_write_routing_url"
FROM (
SELECT CAST(NULL AS BLOB) AS replica_id, CAST(NULL AS BLOB) AS group_id,
       0 AS replica_metadata_id, CAST(NULL AS TEXT) AS replica_server_name,
       0 AS availability_mode, 'ASYNCHRONOUS_COMMIT' AS availability_mode_desc,
       1 AS failover_mode, 'MANUAL' AS failover_mode_desc
WHERE 0 = 1
);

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
SELECT *, CAST(NULL AS TEXT) AS "first_recovery_fork_guid"
FROM (
SELECT database_id, CAST(NULL AS BLOB) AS database_guid,
       CAST(NULL AS BLOB) AS family_guid, 0 AS last_log_backup_lsn,
       CAST(NULL AS BLOB) AS recovery_fork_guid, 0 AS fork_point_lsn
FROM __sys_databases_cache
);

DROP VIEW IF EXISTS __view_sys_destination_data_spaces;
CREATE VIEW __view_sys_destination_data_spaces AS
SELECT s.data_space_id + 65600 AS partition_scheme_id, g.key + 1 AS destination_id,
       COALESCE((SELECT f.data_space_id FROM __view_sys_filegroups f WHERE LOWER(f.name) = LOWER(g.value)), 1) AS data_space_id
FROM __sys_partition_schemes s, json_each(s.filegroups_json) g;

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
SELECT 'hierarchyid' AS name, 240 AS system_type_id, 128 AS user_type_id,
       4 AS schema_id, CAST(NULL AS INTEGER) AS principal_id,
       892 AS max_length, 0 AS precision, 0 AS scale,
       CAST(NULL AS TEXT) AS collation_name,
       1 AS is_nullable, 0 AS is_user_defined, 1 AS is_assembly_type,
       0 AS default_object_id, 0 AS rule_object_id,
       1 AS assembly_id, 'Microsoft.SqlServer.Types.SqlHierarchyId' AS assembly_class,
       1 AS is_binary_ordered, 0 AS is_fixed_length,
       CAST(NULL AS TEXT) AS prog_id,
       'Microsoft.SqlServer.Types.SqlHierarchyId, Microsoft.SqlServer.Types, Version=11.0.0.0, Culture=neutral, PublicKeyToken=89845dcd8080cc91' AS assembly_qualified_name,
       0 AS is_table_type
UNION ALL
SELECT 'geometry' AS name, 240 AS system_type_id, 129 AS user_type_id,
       4 AS schema_id, CAST(NULL AS INTEGER) AS principal_id,
       -1 AS max_length, 0 AS precision, 0 AS scale,
       CAST(NULL AS TEXT) AS collation_name,
       1 AS is_nullable, 0 AS is_user_defined, 1 AS is_assembly_type,
       0 AS default_object_id, 0 AS rule_object_id,
       1 AS assembly_id, 'Microsoft.SqlServer.Types.SqlGeometry' AS assembly_class,
       0 AS is_binary_ordered, 0 AS is_fixed_length,
       CAST(NULL AS TEXT) AS prog_id,
       'Microsoft.SqlServer.Types.SqlGeometry, Microsoft.SqlServer.Types, Version=11.0.0.0, Culture=neutral, PublicKeyToken=89845dcd8080cc91' AS assembly_qualified_name,
       0 AS is_table_type
UNION ALL
SELECT 'geography' AS name, 240 AS system_type_id, 130 AS user_type_id,
       4 AS schema_id, CAST(NULL AS INTEGER) AS principal_id,
       -1 AS max_length, 0 AS precision, 0 AS scale,
       CAST(NULL AS TEXT) AS collation_name,
       1 AS is_nullable, 0 AS is_user_defined, 1 AS is_assembly_type,
       0 AS default_object_id, 0 AS rule_object_id,
       1 AS assembly_id, 'Microsoft.SqlServer.Types.SqlGeography' AS assembly_class,
       0 AS is_binary_ordered, 0 AS is_fixed_length,
       CAST(NULL AS TEXT) AS prog_id,
       'Microsoft.SqlServer.Types.SqlGeography, Microsoft.SqlServer.Types, Version=11.0.0.0, Culture=neutral, PublicKeyToken=89845dcd8080cc91' AS assembly_qualified_name,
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
SELECT *, CAST(NULL AS INTEGER) AS "system_type_id", CAST(NULL AS INTEGER) AS "user_type_id", CAST(NULL AS INTEGER) AS "max_length", CAST(NULL AS INTEGER) AS "precision", CAST(NULL AS INTEGER) AS "scale", CAST(NULL AS TEXT) AS "collation_name", CAST(NULL AS INTEGER) AS "is_singleton"
FROM (
SELECT 0 AS object_id, 0 AS index_id, 0 AS path_id, '' AS path, '' AS name,
       0 AS path_type, '' AS path_type_desc, 0 AS xml_component_id,
       '' AS xquery_type_description, 0 AS is_xquery_type_inferred,
       0 AS xquery_max_length, 0 AS is_xquery_max_length_inferred, 0 AS is_node
WHERE 0 = 1
);

DROP VIEW IF EXISTS __view_sys_sp_databases_view;
CREATE VIEW __view_sys_sp_databases_view AS
SELECT name AS DATABASE_NAME, 1024 AS DATABASE_SIZE, CAST(NULL AS TEXT) AS REMARKS
FROM __sys_databases_cache;

DROP VIEW IF EXISTS __view_sys_sp_tables_view;
CREATE VIEW __view_sys_sp_tables_view AS
SELECT tsql_db_name() AS TABLE_QUALIFIER,
       s.name AS TABLE_OWNER,
       t.name AS TABLE_NAME,
       'TABLE' AS TABLE_TYPE,
       CAST(NULL AS TEXT) AS REMARKS
FROM __sys_tables t
JOIN __sys_schemas s ON s.schema_id = t.schema_id
WHERE t.is_user_table = 1
UNION ALL
SELECT tsql_db_name() AS TABLE_QUALIFIER,
       s.name AS TABLE_OWNER,
       m.name AS TABLE_NAME,
       'VIEW' AS TABLE_TYPE,
       CAST(NULL AS TEXT) AS REMARKS
FROM __sys_modules m
JOIN __sys_schemas s ON s.schema_id = m.schema_id
WHERE m.object_type = 'V';

DROP VIEW IF EXISTS __view_sys_spt_columns_view_managed;
CREATE VIEW __view_sys_spt_columns_view_managed AS
SELECT tsql_db_name() AS TABLE_CATALOG,
       s.name AS TABLE_SCHEMA,
       t.name AS TABLE_NAME,
       c.name AS COLUMN_NAME,
       c.column_id AS ORDINAL_POSITION,
       c.default_definition AS COLUMN_DEFAULT,
       CASE WHEN c.is_nullable = 1 THEN 'YES' ELSE 'NO' END AS IS_NULLABLE,
       tsql_type_name(c.system_type_id) AS DATA_TYPE,
       CASE WHEN c.system_type_id IN (167, 175, 231, 239) THEN c.max_length ELSE NULL END AS CHARACTER_MAXIMUM_LENGTH,
       CASE WHEN c.system_type_id IN (167, 175, 231, 239) THEN c.max_length ELSE NULL END AS CHARACTER_OCTET_LENGTH,
       c.precision AS NUMERIC_PRECISION,
       10 AS NUMERIC_PRECISION_RADIX,
       c.scale AS NUMERIC_SCALE,
       CAST(NULL AS INTEGER) AS DATETIME_PRECISION,
       CAST(NULL AS TEXT) AS CHARACTER_SET_CATALOG,
       CAST(NULL AS TEXT) AS CHARACTER_SET_SCHEMA,
       'UNICODE' AS CHARACTER_SET_NAME,
       CAST(NULL AS TEXT) AS COLLATION_CATALOG,
       c.collation_name AS COLLATION_NAME,
       CAST(NULL AS TEXT) AS DOMAIN_CATALOG,
       CAST(NULL AS TEXT) AS DOMAIN_SCHEMA,
       CAST(NULL AS TEXT) AS DOMAIN_NAME,
       0 AS IS_SPARSE,
       0 AS IS_COLUMN_SET,
       0 AS IS_FILESTREAM
FROM __sys_columns c
JOIN __sys_tables t ON t.object_id = c.object_id
JOIN __sys_schemas s ON s.schema_id = t.schema_id
WHERE t.is_user_table = 1;

DROP VIEW IF EXISTS __view_msdb_syspolicy_configuration;
CREATE VIEW __view_msdb_syspolicy_configuration AS
SELECT 'Enabled' AS name, 0 AS current_value
UNION ALL SELECT 'HistoryRetentionInDays', 0
UNION ALL SELECT 'LogOnSuccess', 0;

DROP VIEW IF EXISTS __view_msdb_syspolicy_system_health_state;
CREATE VIEW __view_msdb_syspolicy_system_health_state AS
SELECT 0 AS health_state_id, 0 AS policy_id, CAST(NULL AS TEXT) AS last_run_date,
       '' AS target_query_expression_with_id, '' AS target_query_expression, 0 AS result
WHERE 0 = 1;

-- P2 High-Value Catalog Views, DMVs & Legacy Views (v0.82)
DROP VIEW IF EXISTS __view_sys_periods;
CREATE VIEW __view_sys_periods AS
SELECT 'SYSTEM_TIME' AS name, 1 AS period_type, 'SYSTEM_TIME_PERIOD' AS period_type_desc,
       s.object_id AS object_id, s.column_id AS start_column_id, e.column_id AS end_column_id
FROM __sys_columns s JOIN __sys_columns e ON e.object_id = s.object_id AND e.generated_always_type = 2
WHERE s.generated_always_type = 1;

DROP VIEW IF EXISTS __view_sys_database_scoped_configurations;
CREATE VIEW __view_sys_database_scoped_configurations AS
WITH known(id, name, initial, type) AS (VALUES
    (1, 'MAXDOP', '0', 'int'),
    (2, 'LEGACY_CARDINALITY_ESTIMATION', '0', 'bit'),
    (3, 'PARAMETER_SNIFFING', '1', 'bit'),
    (4, 'QUERY_OPTIMIZER_HOTFIXES', '0', 'bit'),
    (6, 'IDENTITY_CACHE', '1', 'bit'),
    (7, 'INTERLEAVED_EXECUTION_TVF', '1', 'bit'),
    (8, 'BATCH_MODE_MEMORY_GRANT_FEEDBACK', '1', 'bit'),
    (9, 'BATCH_MODE_ADAPTIVE_JOINS', '1', 'bit'),
    (10, 'TSQL_SCALAR_UDF_INLINING', '1', 'bit'),
    (11, 'ELEVATE_ONLINE', 'OFF', 'text'),
    (12, 'ELEVATE_RESUMABLE', 'OFF', 'text'),
    (13, 'OPTIMIZE_FOR_AD_HOC_WORKLOADS', '0', 'bit'),
    (14, 'XTP_PROCEDURE_EXECUTION_STATISTICS', '0', 'bit'),
    (15, 'XTP_QUERY_EXECUTION_STATISTICS', '0', 'bit'),
    (16, 'ROW_MODE_MEMORY_GRANT_FEEDBACK', '1', 'bit'),
    (17, 'ISOLATE_SECURITY_POLICY_CARDINALITY', '0', 'bit'),
    (18, 'BATCH_MODE_ON_ROWSTORE', '1', 'bit'),
    (19, 'DEFERRED_COMPILATION_TV', '1', 'bit'),
    (20, 'ACCELERATED_PLAN_FORCING', '1', 'bit'),
    (21, 'GLOBAL_TEMPORARY_TABLE_AUTO_DROP', '1', 'bit'),
    (22, 'LIGHTWEIGHT_QUERY_PROFILING', '1', 'bit'),
    (23, 'VERBOSE_TRUNCATION_WARNINGS', '1', 'bit'),
    (24, 'LAST_QUERY_PLAN_STATS', '0', 'bit'),
    (25, 'PAUSED_RESUMABLE_INDEX_ABORT_DURATION_MINUTES', '1440', 'int'),
    (26, 'DW_COMPATIBILITY_LEVEL', '0', 'int'),
    (27, 'EXEC_QUERY_STATS_FOR_SCALAR_FUNCTIONS', '1', 'bit'),
    (28, 'PARAMETER_SENSITIVE_PLAN_OPTIMIZATION', '1', 'bit'),
    (29, 'ASYNC_STATS_UPDATE_WAIT_AT_LOW_PRIORITY', '0', 'bit'),
    (31, 'CE_FEEDBACK', '1', 'bit'),
    (33, 'MEMORY_GRANT_FEEDBACK_PERSISTENCE', '1', 'bit'),
    (34, 'MEMORY_GRANT_FEEDBACK_PERCENTILE_GRANT', '1', 'bit'),
    (35, 'OPTIMIZED_PLAN_FORCING', '1', 'bit'),
    (37, 'DOP_FEEDBACK', '0', 'bit'),
    (38, 'LEDGER_DIGEST_STORAGE_ENDPOINT', 'OFF', 'text'),
    (39, 'FORCE_SHOWPLAN_RUNTIME_PARAMETER_COLLECTION', '0', 'bit'))
SELECT id AS configuration_id, name, tsql_scoped_option('scoped.' || name, initial, type) AS value,
       tsql_scoped_option('secondary.' || name, NULL, type) AS value_for_secondary,
       tsql_scoped_option('scoped.' || name, initial, type) IS tsql_scoped_option('', initial, type)
           AND tsql_scoped_option('secondary.' || name, NULL, type) IS NULL AS is_value_default
FROM known;

DROP VIEW IF EXISTS __view_sys_dm_exec_query_stats;
CREATE VIEW __view_sys_dm_exec_query_stats AS
SELECT X'00' AS sql_handle, 0 AS statement_start_offset, 0 AS statement_end_offset, NULL AS plan_generation_num,
       X'00' AS plan_handle, NULL AS creation_time, NULL AS last_execution_time, 0 AS execution_count,
       0 AS total_worker_time, 0 AS last_worker_time, 0 AS min_worker_time, 0 AS max_worker_time,
       0 AS total_physical_reads, 0 AS last_physical_reads, 0 AS min_physical_reads, 0 AS max_physical_reads,
       0 AS total_logical_writes, 0 AS last_logical_writes, 0 AS min_logical_writes, 0 AS max_logical_writes,
       0 AS total_logical_reads, 0 AS last_logical_reads, 0 AS min_logical_reads, 0 AS max_logical_reads,
       0 AS total_clr_time, 0 AS last_clr_time, 0 AS min_clr_time, 0 AS max_clr_time, 0 AS total_elapsed_time,
       0 AS last_elapsed_time, 0 AS min_elapsed_time, 0 AS max_elapsed_time, NULL AS query_hash,
       NULL AS query_plan_hash, NULL AS total_rows, NULL AS last_rows, NULL AS min_rows, NULL AS max_rows,
       NULL AS statement_sql_handle, NULL AS statement_context_id, NULL AS total_dop, NULL AS last_dop,
       NULL AS min_dop, NULL AS max_dop, NULL AS total_grant_kb, NULL AS last_grant_kb, NULL AS min_grant_kb,
       NULL AS max_grant_kb, NULL AS total_used_grant_kb, NULL AS last_used_grant_kb, NULL AS min_used_grant_kb,
       NULL AS max_used_grant_kb, NULL AS total_ideal_grant_kb, NULL AS last_ideal_grant_kb,
       NULL AS min_ideal_grant_kb, NULL AS max_ideal_grant_kb, NULL AS total_reserved_threads,
       NULL AS last_reserved_threads, NULL AS min_reserved_threads, NULL AS max_reserved_threads,
       NULL AS total_used_threads, NULL AS last_used_threads, NULL AS min_used_threads, NULL AS max_used_threads,
       NULL AS total_columnstore_segment_reads, NULL AS last_columnstore_segment_reads,
       NULL AS min_columnstore_segment_reads, NULL AS max_columnstore_segment_reads,
       NULL AS total_columnstore_segment_skips, NULL AS last_columnstore_segment_skips,
       NULL AS min_columnstore_segment_skips, NULL AS max_columnstore_segment_skips, NULL AS total_spills,
       NULL AS last_spills, NULL AS min_spills, NULL AS max_spills, 0 AS total_num_physical_reads,
       0 AS last_num_physical_reads, 0 AS min_num_physical_reads, 0 AS max_num_physical_reads,
       0 AS total_page_server_reads, 0 AS last_page_server_reads, 0 AS min_page_server_reads,
       0 AS max_page_server_reads, 0 AS total_num_page_server_reads, 0 AS last_num_page_server_reads,
       0 AS min_num_page_server_reads, 0 AS max_num_page_server_reads
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_dm_exec_procedure_stats;
CREATE VIEW __view_sys_dm_exec_procedure_stats AS
SELECT *, 0 AS "last_worker_time", 0 AS "min_worker_time", 0 AS "max_worker_time", 0 AS "total_physical_reads", 0 AS "last_physical_reads", 0 AS "min_physical_reads", 0 AS "max_physical_reads", 0 AS "total_logical_writes", 0 AS "last_logical_writes", 0 AS "min_logical_writes", 0 AS "max_logical_writes", 0 AS "total_logical_reads", 0 AS "last_logical_reads", 0 AS "min_logical_reads", 0 AS "max_logical_reads", 0 AS "last_elapsed_time", 0 AS "min_elapsed_time", 0 AS "max_elapsed_time", CAST(NULL AS INTEGER) AS "total_spills", CAST(NULL AS INTEGER) AS "last_spills", CAST(NULL AS INTEGER) AS "min_spills", CAST(NULL AS INTEGER) AS "max_spills", 0 AS "total_num_physical_reads", 0 AS "last_num_physical_reads", 0 AS "min_num_physical_reads", 0 AS "max_num_physical_reads", 0 AS "total_page_server_reads", 0 AS "last_page_server_reads", 0 AS "min_page_server_reads", 0 AS "max_page_server_reads", 0 AS "total_num_page_server_reads", 0 AS "last_num_page_server_reads", 0 AS "min_num_page_server_reads", 0 AS "max_num_page_server_reads"
FROM (
SELECT 1 AS database_id, object_id, 'P ' AS type, 'SQL_STORED_PROCEDURE' AS type_desc,
       CAST(X'00' AS BLOB) AS sql_handle, CAST(X'00' AS BLOB) AS plan_handle,
       CURRENT_TIMESTAMP AS cached_time, CURRENT_TIMESTAMP AS last_execution_time,
       0 AS execution_count, 0 AS total_worker_time, 0 AS total_elapsed_time
FROM __sys_modules WHERE type = 'P'
);

DROP VIEW IF EXISTS __view_sys_dm_exec_cached_plans;
CREATE VIEW __view_sys_dm_exec_cached_plans AS
SELECT 0 AS bucketid, 0 AS refcounts, 0 AS usecounts, 0 AS size_in_bytes, X'00' AS memory_object_address,
       '' AS cacheobjtype, '' AS objtype, X'00' AS plan_handle, 0 AS pool_id, NULL AS parent_plan_handle
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_dm_exec_cursors;
CREATE VIEW __view_sys_dm_exec_cursors AS
SELECT tsql_spid() AS session_id, 0 AS cursor_id, '' AS name, '' AS properties,
       CURRENT_TIMESTAMP AS creation_time, 0 AS is_open, 0 AS worker_time, 0 AS reads, 0 AS writes
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_dm_tran_active_transactions;
CREATE VIEW __view_sys_dm_tran_active_transactions AS
SELECT tsql_current_transaction_id() AS transaction_id,
       CASE WHEN tsql_session_prop('open_transaction_count') > 0 THEN 'user_transaction' ELSE 'SELECT' END AS name,
       CURRENT_TIMESTAMP AS transaction_begin_time,
       CASE WHEN tsql_session_prop('open_transaction_count') > 0 THEN 1 ELSE 2 END AS transaction_type,
       NULL AS transaction_uow, 2 AS transaction_state, 0 AS transaction_status, 0 AS transaction_status2,
       0 AS dtc_state, 0 AS dtc_status, 0 AS dtc_isolation_level, NULL AS filestream_transaction_id;

DROP VIEW IF EXISTS __view_sys_dm_tran_session_transactions;
CREATE VIEW __view_sys_dm_tran_session_transactions AS
SELECT tsql_spid() AS session_id, tsql_current_transaction_id() AS transaction_id,
       CAST(X'0100000000000000' AS BLOB) AS transaction_descriptor,
       0 AS enlist_count, 1 AS is_user_transaction, 1 AS is_local, 0 AS is_enlisted, 0 AS is_bound,
       0 AS open_transaction_count;

DROP VIEW IF EXISTS __view_sys_dm_tran_database_transactions;
CREATE VIEW __view_sys_dm_tran_database_transactions AS
SELECT *, 0 AS "database_transaction_status", 0 AS "database_transaction_status2", 0 AS "database_transaction_replicate_record_count", 0 AS "database_transaction_log_bytes_reserved", 0 AS "database_transaction_log_bytes_used_system", 0 AS "database_transaction_log_bytes_reserved_system", CAST(NULL AS TEXT) AS "database_transaction_begin_lsn", CAST(NULL AS TEXT) AS "database_transaction_last_lsn", CAST(NULL AS TEXT) AS "database_transaction_most_recent_savepoint_lsn", CAST(NULL AS TEXT) AS "database_transaction_commit_lsn", CAST(NULL AS TEXT) AS "database_transaction_last_rollback_lsn", CAST(NULL AS TEXT) AS "database_transaction_next_undo_lsn"
FROM (
SELECT tsql_current_transaction_id() AS transaction_id,
       COALESCE((SELECT database_id FROM __sys_databases_cache WHERE name = tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1) AS database_id,
       CURRENT_TIMESTAMP AS database_transaction_begin_time, 1 AS database_transaction_type,
       4 AS database_transaction_state, 0 AS database_transaction_log_record_count,
       0 AS database_transaction_log_bytes_used
);

DROP VIEW IF EXISTS __view_sys_dm_tran_current_transaction;
CREATE VIEW __view_sys_dm_tran_current_transaction AS
SELECT tsql_current_transaction_id() AS transaction_id, 0 AS transaction_sequence_num,
       0 AS transaction_is_snapshot, 0 AS first_snapshot_sequence_num,
       0 AS last_transaction_sequence_num, 0 AS first_useful_sequence_num;

DROP VIEW IF EXISTS __view_sys_dm_os_wait_stats;
CREATE VIEW __view_sys_dm_os_wait_stats AS
SELECT 'MISCELLANEOUS' AS wait_type, 0 AS waiting_tasks_count, 0 AS wait_time_ms,
       0 AS max_wait_time_ms, 0 AS signal_wait_time_ms;

DROP VIEW IF EXISTS __view_sys_dm_os_performance_counters;
CREATE VIEW __view_sys_dm_os_performance_counters AS
SELECT 'SQLServer:SQL Statistics' AS object_name, 'Batch Requests/sec' AS counter_name,
       '' AS instance_name, 0 AS cntr_value, 272696576 AS cntr_type;

DROP VIEW IF EXISTS __view_sys_dm_db_file_space_usage;
CREATE VIEW __view_sys_dm_db_file_space_usage AS
SELECT *, CAST(NULL AS INTEGER) AS "modified_extent_page_count"
FROM (
SELECT COALESCE((SELECT database_id FROM __sys_databases_cache WHERE name = tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1) AS database_id,
       1 AS file_id, 1 AS filegroup_id, 1024 AS total_page_count, 128 AS allocated_extent_page_count,
       896 AS unallocated_extent_page_count, 0 AS version_store_reserved_page_count,
       128 AS user_object_reserved_page_count, 0 AS internal_object_reserved_page_count,
       0 AS mixed_extent_page_count
);

DROP VIEW IF EXISTS __view_sys_openkeys;
CREATE VIEW __view_sys_openkeys AS
SELECT 1 AS database_id, tsql_db_name() AS database_name, 0 AS key_id, '' AS key_name,
       '' AS key_guid, CURRENT_TIMESTAMP AS opened_date, 0 AS status
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_database_scoped_credentials;
CREATE VIEW __view_sys_database_scoped_credentials AS
SELECT '' AS name, 0 AS principal_id, 0 AS credential_id, '' AS credential_identity,
       CURRENT_TIMESTAMP AS create_date, CURRENT_TIMESTAMP AS modify_date,
       '' AS target_type, 0 AS target_id
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_sensitivity_classifications;
CREATE VIEW __view_sys_sensitivity_classifications AS
SELECT 1 AS class, 'OBJECT_OR_COLUMN' AS class_desc, 0 AS major_id, 0 AS minor_id,
       '' AS label, '' AS label_id, '' AS information_type, '' AS information_type_id,
       0 AS rank, 'NONE' AS rank_desc
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_server_triggers;
CREATE VIEW __view_sys_server_triggers AS
SELECT '' AS name, 0 AS object_id, 100 AS parent_class, 'SERVER' AS parent_class_desc,
       0 AS parent_id, 'TR' AS type, 'SQL_TRIGGER' AS type_desc,
       CURRENT_TIMESTAMP AS create_date, CURRENT_TIMESTAMP AS modify_date,
       0 AS is_ms_shipped, 0 AS is_disabled
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_sysaltfiles;
CREATE VIEW __view_sys_sysaltfiles AS
SELECT 1 AS fileid, 1 AS groupid, 1024 AS size, -1 AS maxsize, 10 AS growth, 2 AS status,
       0 AS perf, database_id AS dbid, name, name || '.db' AS filename
FROM __sys_databases_cache;

DROP VIEW IF EXISTS __view_sys_sysfiles;
CREATE VIEW __view_sys_sysfiles AS
SELECT 1 AS fileid, 1 AS groupid, 1024 AS size, -1 AS maxsize, 10 AS growth, 2 AS status,
       0 AS perf, tsql_db_name() AS name, tsql_db_name() || '.db' AS filename;

DROP VIEW IF EXISTS __view_sys_sysfilegroups;
CREATE VIEW __view_sys_sysfilegroups AS
SELECT 1 AS groupid, 1 AS allocpolicy, 16 AS status, 'PRIMARY' AS groupname;

DROP VIEW IF EXISTS __view_sys_sysindexkeys;
CREATE VIEW __view_sys_sysindexkeys AS
SELECT ic.object_id AS id, ic.index_id AS indid, ic.column_id AS colid, ic.key_ordinal AS keyno
FROM __sys_index_columns ic;

DROP VIEW IF EXISTS __view_sys_sysconstraints;
CREATE VIEW __view_sys_sysconstraints AS
SELECT object_id AS constid, parent_object_id AS id, 0 AS colid, 0 AS spare1,
       1 AS status, 0 AS actions, 0 AS error
FROM __sys_fks;

DROP VIEW IF EXISTS __view_sys_sysdepends;
CREATE VIEW __view_sys_sysdepends AS
SELECT *, CAST(NULL AS INTEGER) AS "number", 0 AS "deptype"
FROM (
SELECT 0 AS id, 0 AS depid, 0 AS depnumber, 0 AS depdbid, 0 AS depsiteid,
       0 AS status, 0 AS selall, 0 AS resultobj, 0 AS readobj
WHERE 0 = 1
);

DROP VIEW IF EXISTS __view_sys_sysservers;
CREATE VIEW __view_sys_sysservers AS
SELECT *, CAST(NULL AS INTEGER) AS "nonsqlsub"
FROM (
SELECT 0 AS srvid, 1089 AS srvstatus, 'pockettsql' AS srvname, 'SQL Server' AS srvproduct,
       'SQLNCLI' AS providername, 'pockettsql' AS datasource, '' AS location,
       '' AS providerstring, CURRENT_TIMESTAMP AS schemadate, 0 AS topologyx, 0 AS topologyy,
       '' AS catalog, 'pockettsql' AS srvcollation, 0 AS connecttimeout, 0 AS querytimeout,
       'pockettsql' AS srvnetname, 1 AS isremote, 1 AS rpc, 0 AS pub, 0 AS sub, 0 AS dist,
       0 AS dpub, 1 AS rpcout, 1 AS dataaccess, 0 AS collationcompatible, 0 AS system,
       1 AS useremotecollation, 0 AS lazyschemavalidation, '' AS collation
);

DROP VIEW IF EXISTS __view_sys_syslockinfo;
CREATE VIEW __view_sys_syslockinfo AS
SELECT *, 0 AS "req_cryrefcnt"
FROM (
SELECT CAST(X'00' AS BLOB) AS rsc_text, CAST(X'00' AS BLOB) AS rsc_bin, 0 AS rsc_valblk,
       1 AS rsc_dbid, 0 AS rsc_indid, 0 AS rsc_objid, 0 AS rsc_type, 0 AS rsc_flag,
       0 AS req_mode, 0 AS req_status, 0 AS req_refcnt, 0 AS req_crypterrefcnt,
       0 AS req_lifetime, tsql_spid() AS req_spid, 0 AS req_ecid, 0 AS req_ownertype,
       0 AS req_transactionID, 0 AS req_transactionUOW
WHERE 0 = 1
);

DROP VIEW IF EXISTS __view_sys_dm_db_session_space_usage;
CREATE VIEW __view_sys_dm_db_session_space_usage AS
SELECT tsql_spid() AS session_id, 2 AS database_id, 0 AS user_objects_alloc_page_count,
       0 AS user_objects_dealloc_page_count, 0 AS internal_objects_alloc_page_count,
       0 AS internal_objects_dealloc_page_count, 0 AS user_objects_deferred_dealloc_page_count;

DROP VIEW IF EXISTS __view_sys_dm_db_missing_index_details;
CREATE VIEW __view_sys_dm_db_missing_index_details AS
SELECT 0 AS index_handle, 0 AS database_id, 0 AS object_id, NULL AS equality_columns, NULL AS inequality_columns,
       NULL AS included_columns, NULL AS statement
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_dm_db_missing_index_groups;
CREATE VIEW __view_sys_dm_db_missing_index_groups AS
SELECT 0 AS index_group_handle, 0 AS index_handle
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_dm_db_missing_index_group_stats;
CREATE VIEW __view_sys_dm_db_missing_index_group_stats AS
SELECT 0 AS group_handle, NULL AS unique_compiles, NULL AS user_seeks, NULL AS user_scans,
       NULL AS last_user_seek, NULL AS last_user_scan, NULL AS avg_total_user_cost, NULL AS avg_user_impact,
       NULL AS system_seeks, NULL AS system_scans, NULL AS last_system_seek, NULL AS last_system_scan,
       NULL AS avg_total_system_cost, NULL AS avg_system_impact
WHERE 0 = 1;

DROP VIEW IF EXISTS __view_sys_dm_os_waiting_tasks;
CREATE VIEW __view_sys_dm_os_waiting_tasks AS
SELECT CAST(printf('%08d', s.value ->> 'id') AS BLOB) AS waiting_task_address, s.value ->> 'id' AS session_id, 0 AS exec_context_id,
       s.value ->> '$.wait.ms' AS wait_duration_ms, s.value ->> '$.wait.type' AS wait_type, NULL AS resource_address,
       NULL AS blocking_task_address, s.value ->> '$.wait.blocker' AS blocking_session_id,
       NULL AS blocking_exec_context_id,
       CASE WHEN s.value ->> '$.wait.row' = 1
            THEN 'keylock hobtid=' || (4000000 + (s.value ->> '$.wait.object') * 10 + EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = s.value ->> '$.wait.object' AND i.index_id = 1)) || ' dbid=' || (SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = s.value ->> '$.wait.db' COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1) || ' id=lock' || printf('%x', s.value ->> 'id')
                 || ' mode=' || (s.value ->> '$.wait.held') || ' associatedObjectId=' || (4000000 + (s.value ->> '$.wait.object') * 10 + EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = s.value ->> '$.wait.object' AND i.index_id = 1))
            ELSE 'objectlock lockPartition=0 objid=' || COALESCE(s.value ->> '$.wait.object', 0) || ' subresource=FULL dbid=' || (SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = s.value ->> '$.wait.db' COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)
                 || ' id=lock' || printf('%x', s.value ->> 'id') || ' mode=' || (s.value ->> '$.wait.held')
                 || ' associatedObjectId=' || COALESCE(s.value ->> '$.wait.object', 0) END AS resource_description
FROM json_each(tsql_sessions()) s WHERE s.value -> '$.wait' <> 'null';
