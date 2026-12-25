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
-- Start user table object_ids well above SQL Server's low system thresholds
-- (e.g. WHERE object_id > 100) while keeping synthetic PK/UQ (500M + id*100)
-- and DEFAULT (1B + id*1000) IDs disjoint within signed 32-bit INT and
-- preserving existing object_ids on reopened databases.
INSERT INTO sqlite_sequence (name, seq) SELECT '__sys_tables', 100000
    WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = '__sys_tables');
UPDATE sqlite_sequence SET seq = 100000 WHERE name = '__sys_tables' AND seq < 100000;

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
    computed_definition TEXT NULL,
    default_expr TEXT NULL,
    default_definition TEXT NULL,
    default_constraint_name TEXT NULL,
    collation_name TEXT NULL,
    PRIMARY KEY (object_id, column_id)
);

CREATE TABLE IF NOT EXISTS __sys_indexes (
    is_clustered INTEGER,
    object_id INTEGER NOT NULL,
    index_id INTEGER NOT NULL,
    name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
    is_unique INTEGER NOT NULL DEFAULT 0,
    is_primary_key INTEGER NOT NULL DEFAULT 0,
    is_unique_constraint INTEGER NOT NULL DEFAULT 0,
    has_filter INTEGER NOT NULL DEFAULT 0,
    filter_definition TEXT NULL,
    tsql_filter TEXT NULL,
    is_disabled INTEGER NOT NULL DEFAULT 0,
    ignore_dup_key INTEGER NOT NULL DEFAULT 0,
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
    key_index_id INTEGER,
    parent_columns TEXT NOT NULL,
    referenced_columns TEXT NOT NULL,
    delete_referential_action INTEGER NOT NULL DEFAULT 0,
    update_referential_action INTEGER NOT NULL DEFAULT 0,
    is_disabled INTEGER NOT NULL DEFAULT 0,
    is_not_trusted INTEGER NOT NULL DEFAULT 0
);

-- Rows of a foreign key with a varbinary column that have no parent now.
CREATE TABLE IF NOT EXISTS __pql_no_parent (id INTEGER PRIMARY KEY);
CREATE TABLE IF NOT EXISTS __pql_open_references (
    reference INTEGER NOT NULL,
    child INTEGER NOT NULL,
    parent INTEGER NOT NULL REFERENCES __pql_no_parent(id),
    PRIMARY KEY(reference, child)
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
    compatibility_level INTEGER NOT NULL DEFAULT 160,
    collation_name TEXT NOT NULL DEFAULT 'SQL_Latin1_General_CP1_CI_AS'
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

DROP TABLE IF EXISTS __sys_dm_tran_locks_cache;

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
-- Every kind of object numbers itself from its own start, so that no two
-- objects share a number.
UPDATE __sys_fk_columns SET constraint_object_id = constraint_object_id + 7000000 WHERE constraint_object_id < 7000000;
UPDATE __sys_fks SET object_id = object_id + 7000000 WHERE object_id < 7000000;
INSERT INTO sqlite_sequence (name, seq) SELECT '__sys_fks', 7000000
    WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = '__sys_fks');
UPDATE sqlite_sequence SET seq = seq + 7000000 WHERE name = '__sys_fks' AND seq < 7000000;

CREATE TABLE IF NOT EXISTS __sys_rowversion_domain (
    id INTEGER PRIMARY KEY CHECK(id=1),
    domain BLOB NOT NULL CHECK(length(domain)=16)
);
INSERT OR IGNORE INTO __sys_rowversion_domain(id,domain) VALUES(1,randomblob(16));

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
    start_value INTEGER NULL,
    is_cached INTEGER NOT NULL DEFAULT 1,
    cache_size INTEGER NULL,
    system_type_id INTEGER NOT NULL DEFAULT 127,
    user_type_id INTEGER NULL,
    precision INTEGER NOT NULL DEFAULT 19,
    UNIQUE(schema_id, name)
);
INSERT OR IGNORE INTO sqlite_sequence (name, seq) VALUES ('__sys_sequences', 2000000);

-- The names of constraints that the client did not name.
CREATE TABLE IF NOT EXISTS __sys_generated_names (
    parent_object_id INTEGER NOT NULL,
    name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
    PRIMARY KEY (name, parent_object_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS __sys_check_constraints (
    object_id INTEGER PRIMARY KEY AUTOINCREMENT,
    parent_object_id INTEGER NOT NULL,
    parent_column_id INTEGER NOT NULL DEFAULT 0,
    name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
    definition TEXT NOT NULL,
    tsql_definition TEXT NULL,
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

-- The columns that an UPDATE writes to the present row.
CREATE TABLE IF NOT EXISTS __sys_ct_written (
    object_id INTEGER NOT NULL, column_id INTEGER NOT NULL, PRIMARY KEY(object_id, column_id)
) WITHOUT ROWID;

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

-- The capture instances. object_id is the change table, and columns are its columns in JSON.
CREATE TABLE IF NOT EXISTS __sys_captures (
    object_id INTEGER PRIMARY KEY,
    source_object_id INTEGER NOT NULL,
    capture_instance TEXT NOT NULL,
    index_name TEXT NULL,
    columns TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS __sys_cdc_jobs (
    job_type TEXT PRIMARY KEY,
    maxtrans INTEGER NOT NULL,
    maxscans INTEGER NOT NULL,
    continuous INTEGER NOT NULL,
    pollinginterval INTEGER NOT NULL,
    retention INTEGER NOT NULL,
    threshold INTEGER NOT NULL
);

-- The tables, functions and keys that a system procedure created.
CREATE TABLE IF NOT EXISTS __sys_shipped (
    object_id INTEGER PRIMARY KEY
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

-- What a module WITH SCHEMABINDING uses. Column 0 is the object itself.
CREATE TABLE IF NOT EXISTS __sys_module_dependencies (
    object_id INTEGER NOT NULL,
    referenced_id INTEGER NOT NULL,
    column_id INTEGER NOT NULL,
    PRIMARY KEY (object_id, referenced_id, column_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS __ix_module_dependencies ON __sys_module_dependencies (referenced_id, column_id);

-- A permission on one column. State R takes the column out of a permission on
-- the whole object.
CREATE TABLE IF NOT EXISTS __sys_column_permissions (
    major_id INTEGER NOT NULL,
    column_id INTEGER NOT NULL,
    grantee_principal_id INTEGER NOT NULL,
    permission_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
    state TEXT NOT NULL,
    PRIMARY KEY (major_id, column_id, grantee_principal_id, permission_name)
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

-- Custom sequences are independent of SQLite rowids, including descending keys.
CREATE TABLE IF NOT EXISTS __sys_identity_state (
    object_id INTEGER PRIMARY KEY,
    last_value INTEGER CHECK(last_value IS NULL OR typeof(last_value)='integer')
);
CREATE TRIGGER IF NOT EXISTS __pql_drop_identity AFTER DELETE ON __sys_tables
BEGIN
    DELETE FROM __sys_identity_state WHERE object_id=OLD.object_id;
END;

-- A property goes with its object. The other objects never get the number of an earlier one.
CREATE TRIGGER IF NOT EXISTS __pql_drop_schema_properties AFTER DELETE ON __sys_schemas
BEGIN
    DELETE FROM __sys_extended_properties WHERE class = 3 AND major_id = OLD.schema_id;
END;
CREATE TRIGGER IF NOT EXISTS __pql_drop_index_properties AFTER DELETE ON __sys_indexes
BEGIN
    DELETE FROM __sys_extended_properties WHERE class = 7 AND major_id = OLD.object_id AND minor_id = OLD.index_id
        OR class = 1 AND major_id = 500000000 + OLD.object_id * 100 + OLD.index_id AND minor_id = 0;
END;
CREATE TRIGGER IF NOT EXISTS __pql_drop_default_properties AFTER UPDATE OF default_expr ON __sys_columns WHEN NEW.default_expr IS NULL
BEGIN
    DELETE FROM __sys_extended_properties WHERE class = 1 AND major_id = 1000000000 + OLD.object_id * 1000 + OLD.column_id AND minor_id = 0;
END;
