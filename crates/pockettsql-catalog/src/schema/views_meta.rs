use super::*;

const INT: SqlType = SqlType::Int;
const BIGINT: SqlType = SqlType::BigInt;
const SMALLINT: SqlType = SqlType::SmallInt;
const TINYINT: SqlType = SqlType::TinyInt;
const BIT: SqlType = SqlType::Bit;
const DT: SqlType = SqlType::DateTime;
const FLOAT: SqlType = SqlType::Float;
const NV128: SqlType = SqlType::NVarChar(Some(128));
const NV60: SqlType = SqlType::NVarChar(Some(60));
const NV64: SqlType = SqlType::NVarChar(Some(64));
const NV256: SqlType = SqlType::NVarChar(Some(256));
const NV260: SqlType = SqlType::NVarChar(Some(260));
const NV4000: SqlType = SqlType::NVarChar(Some(4000));
const NVMAX: SqlType = SqlType::NVarChar(None);
const V128: SqlType = SqlType::VarChar(Some(128));
const CH2: SqlType = SqlType::Char(2);
const CH1: SqlType = SqlType::Char(1);
const VB85: SqlType = SqlType::VarBinary(Some(85));
const VBMAX: SqlType = SqlType::VarBinary(None);
const GUID: SqlType = SqlType::UniqueIdentifier;

fn view(
    physical: &'static str,
    cols: &[(&str, SqlType, bool)],
) -> (&'static str, Vec<ColumnCatalogMeta>) {
    let metas = cols
        .iter()
        .enumerate()
        .map(|(i, (name, sql_type, nullable))| ColumnCatalogMeta {
            column_id: (i + 1) as i32,
            name: (*name).to_string(),
            sql_type: sql_type.clone(),
            nullable: *nullable,
            is_identity: false,
            identity_seed: 1,
            identity_increment: 1,
            is_primary_key: false,
            is_computed: false,
            default_expr: None,
            collation_name: None,
            masking_function: None,
        })
        .collect();
    (physical, metas)
}

pub fn resolve_system_view(schema: &str, name: &str) -> Option<(&'static str, Vec<ColumnCatalogMeta>)> {
    let s_upper = schema.to_ascii_uppercase();
    let n_upper = name.to_ascii_uppercase();
    match (s_upper.as_str(), n_upper.as_str()) {
        ("SYS", "TABLES") => Some(view("__view_sys_tables", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("type", CH2, false), ("type_desc", NV60, true),
            ("create_date", DT, false), ("modify_date", DT, false), ("is_ms_shipped", BIT, false),
        ])),
        ("SYS", "OBJECTS") | ("SYS", "ALL_OBJECTS") | ("SYS", "SYSTEM_OBJECTS") => Some(view("__view_sys_objects", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("type", CH2, false), ("type_desc", NV60, true),
            ("create_date", DT, false), ("modify_date", DT, false), ("is_ms_shipped", BIT, false),
        ])),
        ("SYS", "SCHEMAS") => Some(view("__view_sys_schemas", &[
            ("name", NV128, false), ("schema_id", INT, false), ("principal_id", INT, false),
        ])),
        ("SYS", "COLUMNS") | ("SYS", "ALL_COLUMNS") | ("SYS", "SYSTEM_COLUMNS") => Some(view("__view_sys_columns", &[
            ("object_id", INT, false), ("name", NV128, true), ("column_id", INT, false),
            ("system_type_id", TINYINT, false), ("user_type_id", INT, false),
            ("max_length", SMALLINT, false), ("precision", TINYINT, false), ("scale", TINYINT, false),
            ("collation_name", NV128, true), ("is_nullable", BIT, true), ("is_identity", BIT, false),
            ("is_computed", BIT, false), ("default_object_id", INT, false), ("encryption_type", INT, true),
            ("encryption_type_desc", NV64, true), ("encryption_algorithm_name", NV128, true),
            ("column_encryption_key_id", INT, true),
        ])),
        ("SYS", "TYPES") => Some(view("__view_sys_types", &[
            ("name", NV128, false), ("system_type_id", TINYINT, false), ("user_type_id", INT, false),
            ("schema_id", INT, false), ("principal_id", INT, true), ("max_length", SMALLINT, false),
            ("precision", TINYINT, false), ("scale", TINYINT, false), ("collation_name", NV128, true),
            ("is_nullable", BIT, true), ("is_user_defined", BIT, false), ("is_assembly_type", BIT, false),
            ("default_object_id", INT, false), ("rule_object_id", INT, false), ("is_table_type", BIT, false),
        ])),
        ("SYS", "INDEXES") => Some(view("__view_sys_indexes", &[
            ("object_id", INT, false), ("name", NV128, true), ("index_id", INT, false),
            ("type", TINYINT, false), ("type_desc", NV60, true), ("is_unique", BIT, true),
            ("is_primary_key", BIT, true), ("is_unique_constraint", BIT, true), ("has_filter", BIT, false),
            ("filter_definition", NVMAX, true), ("is_disabled", BIT, false),
        ])),
        ("SYS", "STATS") => Some(view("__view_sys_stats", &[
            ("object_id", INT, false), ("name", NV128, true), ("stats_id", INT, false),
            ("auto_created", BIT, true), ("user_created", BIT, true), ("no_recompute", BIT, true),
        ])),
        ("SYS", "FOREIGN_KEYS") => Some(view("__view_sys_foreign_keys", &[
            ("name", NV128, false), ("object_id", INT, false), ("parent_object_id", INT, false),
            ("referenced_object_id", INT, false), ("delete_referential_action", TINYINT, true),
            ("update_referential_action", TINYINT, true), ("schema_id", INT, false),
            ("is_disabled", BIT, false), ("is_not_trusted", BIT, false),
        ])),
        ("SYS", "DATABASES") => Some(view("__view_sys_databases", &[
            ("name", NV128, false), ("database_id", INT, false), ("create_date", DT, false),
            ("collation_name", NV128, true), ("compatibility_level", TINYINT, false),
            ("owner_sid", VB85, true), ("user_access", TINYINT, true), ("user_access_desc", NV60, true),
            ("is_read_only", BIT, true), ("is_auto_close_on", BIT, false), ("is_auto_shrink_on", BIT, true),
            ("state", TINYINT, true), ("state_desc", NV60, true), ("is_cleanly_shutdown", BIT, true),
            ("is_supplemental_logging_enabled", BIT, true), ("snapshot_isolation_state", TINYINT, true),
            ("snapshot_isolation_state_desc", NV60, true), ("is_read_committed_snapshot_on", BIT, true),
            ("recovery_model", TINYINT, true), ("recovery_model_desc", NV60, true),
            ("page_verify_option", TINYINT, true), ("page_verify_option_desc", NV60, true),
            ("is_auto_create_stats_on", BIT, true), ("is_auto_create_stats_incremental_on", BIT, true),
            ("is_auto_update_stats_on", BIT, true), ("is_auto_update_stats_async_on", BIT, true),
            ("is_ansi_null_default_on", BIT, true), ("is_ansi_nulls_on", BIT, true),
            ("is_ansi_padding_on", BIT, true), ("is_ansi_warnings_on", BIT, true),
            ("is_arithabort_on", BIT, true), ("is_concat_null_yields_null_on", BIT, true),
            ("is_numeric_roundabort_on", BIT, true), ("is_quoted_identifier_on", BIT, true),
            ("is_recursive_triggers_on", BIT, true), ("is_cursor_close_on_commit_on", BIT, true),
            ("is_local_cursor_default", BIT, true), ("is_fulltext_enabled", BIT, true),
            ("is_trustworthy_on", BIT, true), ("is_db_chaining_on", BIT, true),
            ("is_parameterization_forced", BIT, true), ("is_master_key_encrypted_by_server", BIT, false),
            ("is_query_store_on", BIT, true), ("is_published", BIT, false), ("is_subscribed", BIT, false),
            ("is_merge_published", BIT, false), ("is_distributor", BIT, false),
            ("is_sync_with_backup", BIT, false), ("service_broker_guid", GUID, true),
            ("is_broker_enabled", BIT, false), ("log_reuse_wait", TINYINT, true),
            ("log_reuse_wait_desc", NV60, true), ("is_date_correlation_on", BIT, false),
            ("is_cdc_enabled", BIT, false), ("is_encrypted", BIT, true),
            ("is_honor_broker_priority_on", BIT, true), ("replica_id", GUID, true),
            ("group_database_id", GUID, true), ("resource_pool_id", INT, true),
            ("default_language_lcid", SMALLINT, true), ("default_language_name", NV128, true),
            ("default_fulltext_language_lcid", INT, true), ("default_fulltext_language_name", NV128, true),
            ("is_nested_triggers_on", BIT, true), ("is_transform_noise_words_on", BIT, true),
            ("two_digit_year_cutoff", SMALLINT, true), ("containment", TINYINT, true),
            ("containment_desc", NV60, true), ("target_recovery_time_in_seconds", INT, true),
            ("delayed_durability", INT, true), ("delayed_durability_desc", NV60, true),
            ("is_memory_optimized_elevate_to_snapshot_on", BIT, true), ("is_federation_member", BIT, true),
            ("is_remote_data_archive_enabled", BIT, true), ("is_mixed_page_allocation_on", BIT, true),
            ("is_temporal_history_retention_enabled", BIT, true), ("catalog_collation_type", INT, false),
            ("catalog_collation_type_desc", NV60, true), ("physical_database_name", NV128, true),
            ("is_result_set_caching_on", BIT, true), ("is_accelerated_database_recovery_on", BIT, true),
            ("is_tempdb_spill_to_remote_store", BIT, true), ("is_stale_page_detection_on", BIT, true),
            ("is_memory_optimized_enabled", BIT, true), ("is_ledger_on", BIT, true),
        ])),
        ("SYS", "SYSLANGUAGES") | ("DBO", "SYSLANGUAGES") => Some(view("__view_sys_syslanguages", &[
            ("langid", SMALLINT, false), ("dateformat", SqlType::NChar(3), false),
            ("datefirst", TINYINT, false), ("upgrade", INT, false), ("name", NV128, false),
            ("alias", NV128, false), ("months", SqlType::NVarChar(Some(372)), true),
            ("shortmonths", SqlType::NVarChar(Some(132)), true),
            ("days", SqlType::NVarChar(Some(217)), true), ("lcid", INT, false),
            ("msglangid", SMALLINT, false),
        ])),
        ("SYS", "INDEX_COLUMNS") => Some(view("__view_sys_index_columns", &[
            ("object_id", INT, false), ("index_id", INT, false), ("index_column_id", INT, false),
            ("column_id", INT, false), ("key_ordinal", TINYINT, false), ("is_descending_key", BIT, true),
            ("is_included_column", BIT, true),
        ])),
        ("SYS", "FOREIGN_KEY_COLUMNS") => Some(view("__view_sys_foreign_key_columns", &[
            ("constraint_object_id", INT, false), ("constraint_column_id", INT, false),
            ("parent_object_id", INT, false), ("parent_column_id", INT, false),
            ("referenced_object_id", INT, false), ("referenced_column_id", INT, false),
        ])),
        ("SYS", "DEFAULT_CONSTRAINTS") => Some(view("__view_sys_default_constraints", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("parent_column_id", INT, false), ("definition", NVMAX, true),
        ])),
        ("SYS", "PROCEDURES") => Some(view("__view_sys_procedures", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("type", CH2, false), ("type_desc", NV60, true),
            ("create_date", DT, false), ("modify_date", DT, false), ("is_ms_shipped", BIT, false),
        ])),
        ("SYS", "VIEWS") | ("SYS", "ALL_VIEWS") => Some(view("__view_sys_views", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("principal_id", INT, true), ("type", CH2, false),
            ("type_desc", NV60, true), ("create_date", DT, false), ("modify_date", DT, false),
            ("is_ms_shipped", BIT, false), ("is_published", BIT, false), ("is_schema_published", BIT, false),
            ("is_replicated", BIT, true), ("has_replication_filter", BIT, true),
            ("has_opaque_metadata", BIT, false), ("has_unchecked_assembly_data", BIT, false),
            ("with_check_option", BIT, false), ("is_date_correlation_view", BIT, false),
            ("is_tracked_by_cdc", BIT, true), ("has_snapshot", BIT, true),
            ("ledger_view_type", TINYINT, true), ("ledger_view_type_desc", NV60, true),
            ("is_dropped_ledger_view", BIT, true),
        ])),
        ("SYS", "SQL_MODULES") | ("SYS", "ALL_SQL_MODULES") => Some(view("__view_sys_sql_modules", &[
            ("object_id", INT, false), ("definition", NVMAX, true), ("uses_ansi_nulls", BIT, true),
            ("uses_quoted_identifier", BIT, true), ("is_schema_bound", BIT, true),
            ("uses_database_collation", BIT, true), ("is_recompiled", BIT, true),
            ("null_on_null_input", BIT, true), ("execute_as_principal_id", INT, true),
            ("uses_native_compilation", BIT, true), ("inline_type", BIT, true), ("is_inlineable", BIT, true),
        ])),
        ("SYS", "SYSCOMMENTS") | ("DBO", "SYSCOMMENTS") => Some(view("__view_sys_syscomments", &[
            ("id", INT, false), ("number", SMALLINT, false), ("colid", SMALLINT, false),
            ("status", SMALLINT, false), ("ctext", SqlType::VarBinary(Some(8000)), true),
            ("texttype", SMALLINT, true), ("language", SMALLINT, true), ("encrypted", BIT, false),
            ("compressed", BIT, false), ("text", NVMAX, true),
        ])),
        ("SYS", "SYSOBJECTS") | ("DBO", "SYSOBJECTS") => Some(view("__view_sys_sysobjects", &[
            ("name", NV128, false), ("id", INT, false), ("xtype", CH2, false), ("uid", SMALLINT, true),
            ("info", SMALLINT, true), ("status", INT, true), ("base_schema_ver", INT, true),
            ("replinfo", INT, true), ("parent_obj", INT, false), ("crdate", DT, false),
            ("ftcatid", SMALLINT, true), ("schema_ver", INT, true), ("stats_schema_ver", INT, true),
            ("type", CH2, true), ("userstat", SMALLINT, true), ("sysstat", SMALLINT, true),
            ("indexdel", SMALLINT, true), ("refdate", DT, false), ("version", INT, true),
            ("deltrig", INT, true), ("instrig", INT, true), ("updtrig", INT, true), ("seltrig", INT, true),
            ("category", INT, true), ("cache", SMALLINT, true),
        ])),
        ("SYS", "DATABASE_PRINCIPALS") => Some(view("__view_sys_database_principals", &[
            ("name", NV128, false), ("principal_id", INT, false), ("type", CH1, false),
            ("type_desc", NV60, true), ("default_schema_name", NV128, true), ("create_date", DT, false),
            ("is_fixed_role", BIT, false), ("sid", VB85, true),
        ])),
        ("SYS", "SQL_LOGINS") => Some(view("__view_sys_sql_logins", &[
            ("name", NV128, false), ("principal_id", INT, false), ("is_disabled", BIT, true),
            ("default_database_name", NV128, true),
        ])),
        ("INFORMATION_SCHEMA", "TABLE_CONSTRAINTS") => Some(view("__view_info_table_constraints", &[
            ("CONSTRAINT_CATALOG", NV128, true), ("CONSTRAINT_SCHEMA", NV128, true),
            ("CONSTRAINT_NAME", NV128, false), ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true),
            ("TABLE_NAME", NV128, false), ("CONSTRAINT_TYPE", SqlType::VarChar(Some(11)), true),
            ("IS_DEFERRABLE", SqlType::VarChar(Some(2)), false),
            ("INITIALLY_DEFERRED", SqlType::VarChar(Some(2)), false),
        ])),
        ("INFORMATION_SCHEMA", "KEY_COLUMN_USAGE") => Some(view("__view_info_key_column_usage", &[
            ("CONSTRAINT_CATALOG", NV128, true), ("CONSTRAINT_SCHEMA", NV128, true),
            ("CONSTRAINT_NAME", NV128, false), ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true),
            ("TABLE_NAME", NV128, false), ("COLUMN_NAME", NV128, true), ("ORDINAL_POSITION", INT, true),
        ])),
        ("INFORMATION_SCHEMA", "CONSTRAINT_COLUMN_USAGE") => Some(view("__view_info_constraint_column_usage", &[
            ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
            ("COLUMN_NAME", NV128, true), ("CONSTRAINT_CATALOG", NV128, true),
            ("CONSTRAINT_SCHEMA", NV128, true), ("CONSTRAINT_NAME", NV128, false),
        ])),
        ("INFORMATION_SCHEMA", "ROUTINES") => Some(view("__view_info_routines", &[
            ("SPECIFIC_CATALOG", NV128, true), ("SPECIFIC_SCHEMA", NV128, true),
            ("SPECIFIC_NAME", NV128, false), ("ROUTINE_CATALOG", NV128, true),
            ("ROUTINE_SCHEMA", NV128, true), ("ROUTINE_NAME", NV128, false),
            ("ROUTINE_TYPE", SqlType::NVarChar(Some(20)), true), ("ROUTINE_DEFINITION", NVMAX, true),
            ("CREATED", DT, true), ("LAST_ALTERED", DT, true),
        ])),
        ("INFORMATION_SCHEMA", "SCHEMATA") => Some(view("__view_info_schemata", &[
            ("CATALOG_NAME", NV128, true), ("SCHEMA_NAME", NV128, false), ("SCHEMA_OWNER", NV128, true),
            ("DEFAULT_CHARACTER_SET_CATALOG", NV128, true), ("DEFAULT_CHARACTER_SET_SCHEMA", NV128, true),
            ("DEFAULT_CHARACTER_SET_NAME", NV128, true),
        ])),
        ("INFORMATION_SCHEMA", "TABLES") => Some(view("__view_info_tables", &[
            ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
            ("TABLE_TYPE", SqlType::VarChar(Some(10)), true),
        ])),
        ("INFORMATION_SCHEMA", "COLUMNS") => Some(view("__view_info_columns", &[
            ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
            ("COLUMN_NAME", NV128, true), ("ORDINAL_POSITION", INT, true), ("COLUMN_DEFAULT", NV4000, true),
            ("IS_NULLABLE", SqlType::VarChar(Some(3)), true), ("DATA_TYPE", NV128, true),
            ("CHARACTER_MAXIMUM_LENGTH", INT, true), ("CHARACTER_OCTET_LENGTH", INT, true),
            ("NUMERIC_PRECISION", TINYINT, true), ("NUMERIC_PRECISION_RADIX", SMALLINT, true),
            ("NUMERIC_SCALE", INT, true), ("DATETIME_PRECISION", SMALLINT, true),
            ("CHARACTER_SET_CATALOG", NV128, true), ("CHARACTER_SET_SCHEMA", NV128, true),
            ("CHARACTER_SET_NAME", NV128, true), ("COLLATION_CATALOG", NV128, true),
            ("COLLATION_SCHEMA", NV128, true), ("COLLATION_NAME", NV128, true),
            ("DOMAIN_CATALOG", NV128, true), ("DOMAIN_SCHEMA", NV128, true), ("DOMAIN_NAME", NV128, true),
        ])),
        ("SYS", "SEQUENCES") => Some(view("__view_sys_sequences", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("type", CH2, false), ("type_desc", NV60, true),
            ("start_value", BIGINT, false), ("increment", BIGINT, false), ("minimum_value", BIGINT, true),
            ("maximum_value", BIGINT, true), ("is_cycling", BIT, false), ("current_value", BIGINT, false),
        ])),
        ("SYS", "KEY_CONSTRAINTS") => Some(view("__view_sys_key_constraints", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("type", CH2, false), ("type_desc", NV60, true),
            ("unique_index_id", INT, true),
        ])),
        ("SYS", "CHECK_CONSTRAINTS") => Some(view("__view_sys_check_constraints", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("parent_column_id", INT, false), ("definition", NVMAX, true),
            ("is_disabled", BIT, false), ("is_not_trusted", BIT, false),
        ])),
        ("SYS", "PARTITION_FUNCTIONS") => Some(view("__view_sys_partition_functions", &[
            ("name", NV128, false), ("function_id", INT, false), ("type", CH2, false),
            ("type_desc", NV60, true), ("fanout", INT, false), ("boundary_value_on_right", BIT, false),
        ])),
        ("SYS", "PARTITION_RANGE_VALUES") => Some(view("__view_sys_partition_range_values", &[
            ("function_id", INT, false), ("boundary_id", INT, false), ("parameter_id", INT, false),
            ("value", NVMAX, true),
        ])),
        ("SYS", "PARTITION_SCHEMES") => Some(view("__view_sys_partition_schemes", &[
            ("name", NV128, false), ("data_space_id", INT, false), ("type", CH2, false),
            ("type_desc", NV60, true), ("function_id", INT, false),
        ])),
        ("SYS", "TRIGGERS") => Some(view("__view_sys_triggers", &[
            ("name", NV128, false), ("object_id", INT, false), ("parent_class", TINYINT, false),
            ("parent_class_desc", NV60, true), ("parent_id", INT, false), ("type", CH2, false),
            ("type_desc", NV60, true), ("is_instead_of_trigger", BIT, false), ("is_disabled", BIT, false),
            ("create_date", DT, false), ("modify_date", DT, false),
        ])),
        ("SYS", "TRIGGER_EVENTS") => Some(view("__view_sys_trigger_events", &[
            ("object_id", INT, false), ("type", INT, false), ("type_desc", NV60, true),
        ])),
        ("SYS", "PARAMETERS") => Some(view("__view_sys_parameters", &[
            ("object_id", INT, false), ("name", NV128, true), ("parameter_id", INT, false),
            ("system_type_id", TINYINT, false), ("user_type_id", INT, false),
            ("max_length", SMALLINT, false), ("precision", TINYINT, false), ("scale", TINYINT, false),
            ("is_output", BIT, false), ("is_cursor_ref", BIT, false), ("has_default_value", BIT, false),
            ("is_xml_document", BIT, false), ("default_value", SqlType::SqlVariant, true),
            ("xml_collection_id", INT, false), ("is_readonly", BIT, false), ("is_nullable", BIT, true),
            ("encryption_type", INT, true), ("encryption_type_desc", NV64, true),
            ("encryption_algorithm_name", NV128, true), ("column_encryption_key_id", INT, true),
            ("column_encryption_key_database_name", NV128, true),
        ])),
        ("SYS", "IDENTITY_COLUMNS") => Some(view("__view_sys_identity_columns", &[
            ("object_id", INT, false), ("name", NV128, true), ("column_id", INT, false),
            ("system_type_id", TINYINT, false), ("user_type_id", INT, false),
            ("max_length", SMALLINT, false), ("precision", TINYINT, false), ("scale", TINYINT, false),
            ("seed_value", BIGINT, true), ("increment_value", BIGINT, true), ("last_value", BIGINT, true),
        ])),
        ("SYS", "COMPUTED_COLUMNS") => Some(view("__view_sys_computed_columns", &[
            ("object_id", INT, false), ("name", NV128, true), ("column_id", INT, false),
            ("system_type_id", TINYINT, false), ("user_type_id", INT, false), ("definition", NVMAX, true),
            ("is_persisted", BIT, false),
        ])),
        ("SYS", "TABLE_TYPES") => Some(view("__view_sys_table_types", &[
            ("name", NV128, false), ("system_type_id", TINYINT, false), ("user_type_id", INT, false),
            ("schema_id", INT, false), ("type_table_object_id", INT, false), ("is_user_defined", BIT, false),
            ("is_table_type", BIT, false),
        ])),
        ("SYS", "SYNONYMS") => Some(view("__view_sys_synonyms", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("type", CH2, false), ("type_desc", NV60, true),
            ("base_object_name", SqlType::NVarChar(Some(1035)), true), ("create_date", DT, false),
            ("modify_date", DT, false),
        ])),
        ("SYS", "EXTENDED_PROPERTIES") => Some(view("__view_sys_extended_properties", &[
            ("class", TINYINT, false), ("class_desc", NV60, true), ("major_id", INT, false),
            ("minor_id", INT, false), ("name", NV128, false), ("value", NVMAX, true),
        ])),
        ("SYS", "PARTITIONS") => Some(view("__view_sys_partitions", &[
            ("partition_id", BIGINT, false), ("object_id", INT, false), ("index_id", INT, false),
            ("partition_number", INT, false), ("hobt_id", BIGINT, false), ("rows", BIGINT, true),
            ("filestream_filegroup_id", SMALLINT, false), ("data_compression", TINYINT, false),
            ("data_compression_desc", NV60, true), ("xml_compression", BIT, true),
            ("xml_compression_desc", NV60, true),
        ])),
        ("SYS", "ALLOCATION_UNITS") => Some(view("__view_sys_allocation_units", &[
            ("allocation_unit_id", BIGINT, false), ("type", TINYINT, false), ("type_desc", NV60, true),
            ("container_id", BIGINT, false), ("total_pages", BIGINT, false), ("used_pages", BIGINT, false),
            ("data_pages", BIGINT, false),
        ])),
        ("SYS", "DATABASE_FILES") => Some(view("__view_sys_database_files", &[
            ("file_id", INT, false), ("type", TINYINT, false), ("type_desc", NV60, true),
            ("name", NV128, false), ("physical_name", NV260, false), ("state", TINYINT, true),
            ("state_desc", NV60, true), ("size", INT, false),
        ])),
        ("SYS", "MASTER_FILES") => Some(view("__view_sys_master_files", &[
            ("database_id", INT, false), ("file_id", INT, false), ("type", TINYINT, false),
            ("type_desc", NV60, true), ("name", NV128, false), ("physical_name", NV260, false),
            ("state", TINYINT, true), ("state_desc", NV60, true), ("size", INT, false),
        ])),
        ("SYS", "SERVER_PRINCIPALS") => Some(view("__view_sys_server_principals", &[
            ("name", NV128, false), ("principal_id", INT, false), ("sid", VB85, true), ("type", CH1, false),
            ("type_desc", NV60, true), ("is_disabled", BIT, true), ("create_date", DT, true),
            ("modify_date", DT, true), ("default_database_name", NV128, true),
            ("default_language_name", NV128, true), ("credential_id", INT, true),
            ("owning_principal_id", INT, true), ("is_fixed_role", BIT, false),
        ])),
        ("SYS", "SYSPROCESSES") | ("DBO", "SYSPROCESSES") => Some(view("__view_sys_sysprocesses", &[
            ("spid", SMALLINT, false), ("blocked", SMALLINT, false), ("dbid", SMALLINT, false),
            ("loginame", NV128, true), ("loginname", NV128, true),
            ("status", SqlType::NVarChar(Some(30)), true), ("cmd", SqlType::NVarChar(Some(16)), true),
            ("db_name", NV128, true), ("hostname", SqlType::NChar(128), true),
            ("program_name", SqlType::NChar(128), true), ("nt_domain", SqlType::NChar(128), true),
            ("nt_username", SqlType::NChar(128), true), ("net_address", SqlType::NChar(12), true),
            ("net_library", SqlType::NChar(12), true), ("ecid", SMALLINT, false), ("kpid", SMALLINT, false),
            ("hostprocess", SqlType::NChar(10), true),
        ])),
        ("SYS", "SPT_TABLECOLLATIONS_VIEW") | ("DBO", "SPT_TABLECOLLATIONS_VIEW") => Some(view("__view_sys_spt_tablecollations_view", &[
            ("object_id", INT, false), ("schema_id", INT, false), ("colid", INT, false),
            ("name", V128, false), ("tds_collation_28", SqlType::Binary(5), true),
            ("tds_collation_90", SqlType::Binary(5), true), ("tds_collation_100", SqlType::Binary(5), true),
            ("collation_28", NV128, true), ("collation_90", NV128, true), ("collation_100", NV128, true),
        ])),
        ("SYS", "DM_EXEC_SESSIONS") => Some(view("__view_sys_dm_exec_sessions", &[
            ("session_id", SMALLINT, false), ("login_name", NV128, false), ("host_name", NV128, true),
            ("program_name", NV128, true), ("status", SqlType::NVarChar(Some(30)), false),
            ("collation_name", NV128, true), ("language", NV128, true), ("client_version", INT, true),
            ("client_interface_name", SqlType::NVarChar(Some(32)), true),
            ("date_format", SqlType::NVarChar(Some(3)), true), ("date_first", SMALLINT, false),
            ("text_size", INT, false), ("quoted_identifier", BIT, false), ("arithabort", BIT, false),
            ("ansi_null_dflt_on", BIT, false), ("ansi_defaults", BIT, false), ("ansi_warnings", BIT, false),
            ("ansi_padding", BIT, false), ("ansi_nulls", BIT, false),
            ("concat_null_yields_null", BIT, false), ("transaction_isolation_level", SMALLINT, false),
            ("lock_timeout", INT, false), ("deadlock_priority", INT, false), ("row_count", BIGINT, false),
            ("prev_error", INT, false), ("original_login_name", NV128, false), ("nt_domain", NV128, true),
            ("nt_user_name", NV128, true), ("login_time", DT, false), ("host_process_id", INT, true),
            ("database_id", SMALLINT, false), ("is_user_process", BIT, false),
        ])),
        ("SYS", "SYSDATABASES") | ("DBO", "SYSDATABASES") => Some(view("__view_sys_sysdatabases", &[
            ("name", NV128, false), ("dbid", SMALLINT, true), ("sid", VB85, true), ("mode", SMALLINT, true),
            ("status", INT, true), ("status2", INT, true), ("crdate", DT, false), ("reserved", DT, false),
            ("category", INT, true), ("cmptlevel", TINYINT, false), ("filename", NV260, true),
            ("version", SMALLINT, true),
        ])),
        ("SYS", "DM_EXEC_CONNECTIONS") => Some(view("__view_sys_dm_exec_connections", &[
            ("session_id", INT, true), ("connection_id", INT, true),
            ("net_transport", SqlType::NVarChar(Some(40)), false),
            ("protocol_type", SqlType::NVarChar(Some(40)), true), ("protocol_version", INT, true),
            ("endpoint_id", INT, true), ("encrypt_option", SqlType::NVarChar(Some(40)), false),
            ("auth_scheme", SqlType::NVarChar(Some(40)), false), ("node_affinity", SMALLINT, false),
            ("num_reads", INT, true), ("num_writes", INT, true), ("connect_time", DT, false),
            ("client_net_address", SqlType::VarChar(Some(48)), true), ("client_tcp_port", INT, true),
            ("local_net_address", SqlType::VarChar(Some(48)), true), ("local_tcp_port", INT, true),
            ("most_recent_sql_handle", SqlType::VarBinary(Some(64)), true),
        ])),
        ("SYS", "DM_EXEC_REQUESTS") => Some(view("__view_sys_dm_exec_requests", &[
            ("session_id", SMALLINT, false), ("request_id", INT, false),
            ("status", SqlType::NVarChar(Some(30)), false), ("command", SqlType::NVarChar(Some(32)), false),
            ("blocking_session_id", SMALLINT, false),
        ])),
        ("SYS", "DM_DB_INDEX_USAGE_STATS") => Some(view("__view_sys_dm_db_index_usage_stats", &[
            ("database_id", SMALLINT, false), ("object_id", INT, false), ("index_id", INT, false),
            ("user_seeks", BIGINT, false), ("user_scans", BIGINT, false), ("user_lookups", BIGINT, false),
            ("user_updates", BIGINT, false),
        ])),
        ("SYS", "FULLTEXT_CATALOGS") => Some(view("__view_sys_fulltext_catalogs", &[
            ("fulltext_catalog_id", INT, false), ("name", NV128, false), ("is_default", BIT, false),
        ])),
        ("SYS", "FULLTEXT_INDEXES") => Some(view("__view_sys_fulltext_indexes", &[
            ("object_id", INT, false), ("unique_index_id", INT, false), ("fulltext_catalog_id", INT, false),
            ("is_enabled", BIT, false),
        ])),
        ("SYS", "SERVICE_MESSAGE_TYPES") => Some(view("__view_sys_service_message_types", &[
            ("message_type_id", INT, false), ("name", NV128, false), ("validation", CH2, false),
        ])),
        ("SYS", "SERVICE_CONTRACTS") => Some(view("__view_sys_service_contracts", &[
            ("service_contract_id", INT, false), ("name", NV128, false),
        ])),
        ("SYS", "SERVICE_QUEUES") => Some(view("__view_sys_service_queues", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("type", CH2, false), ("type_desc", NV60, true),
            ("is_receive_enabled", BIT, false), ("is_enqueue_enabled", BIT, false),
        ])),
        ("SYS", "SERVICES") => Some(view("__view_sys_services", &[
            ("service_id", INT, false), ("name", NV128, false), ("service_queue_id", INT, false),
        ])),
        ("SYS", "TIME_ZONE_INFO") => Some(view("__view_sys_time_zone_info", &[
            ("name", NV128, false), ("current_utc_offset", SqlType::NVarChar(Some(6)), false),
            ("is_currently_dst", BIT, false),
        ])),
        ("SYS", "DATABASE_ROLE_MEMBERS") => Some(view("__view_sys_database_role_members", &[
            ("role_principal_id", INT, false), ("member_principal_id", INT, false),
        ])),
        ("SYS", "DATABASE_PERMISSIONS") => Some(view("__view_sys_database_permissions", &[
            ("class_desc", NV60, false), ("major_id", INT, false), ("grantee_principal_id", INT, false),
            ("permission_name", NV128, false), ("state", CH1, false),
        ])),
        ("SYS", "SECURITY_POLICIES") => Some(view("__view_sys_security_policies", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("is_enabled", BIT, false),
        ])),
        ("SYS", "SECURITY_PREDICATES") => Some(view("__view_sys_security_predicates", &[
            ("object_id", INT, false), ("security_predicate_id", INT, false),
            ("target_object_id", INT, false), ("predicate_definition", NVMAX, true),
            ("predicate_type", INT, false), ("predicate_type_desc", NV60, true),
        ])),
        ("SYS", "MASKED_COLUMNS") => Some(view("__view_sys_masked_columns", &[
            ("object_id", INT, false), ("column_id", INT, false), ("name", NV128, false),
            ("is_masked", BIT, false), ("masking_function", NV4000, true),
        ])),
        ("SYS", "CONFIGURATIONS") => Some(view("__view_sys_configurations", &[
            ("configuration_id", INT, false), ("name", NV128, false), ("value", SqlType::SqlVariant, true),
            ("minimum", SqlType::SqlVariant, true), ("maximum", SqlType::SqlVariant, true),
            ("value_in_use", SqlType::SqlVariant, true),
            ("description", SqlType::NVarChar(Some(255)), false), ("is_dynamic", BIT, false),
            ("is_advanced", BIT, false),
        ])),
        ("SYS", "FILEGROUPS") => Some(view("__view_sys_filegroups", &[
            ("name", NV128, false), ("data_space_id", INT, false), ("type", CH2, false),
            ("type_desc", NV60, false), ("is_default", BIT, false),
        ])),
        ("INFORMATION_SCHEMA", "VIEWS") => Some(view("__view_info_views", &[
            ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
            ("VIEW_DEFINITION", NVMAX, true), ("CHECK_OPTION", SqlType::VarChar(Some(7)), true),
            ("IS_UPDATABLE", SqlType::VarChar(Some(2)), false),
        ])),
        ("INFORMATION_SCHEMA", "REFERENTIAL_CONSTRAINTS") => Some(view("__view_info_referential_constraints", &[
            ("CONSTRAINT_CATALOG", NV128, true), ("CONSTRAINT_SCHEMA", NV128, true),
            ("CONSTRAINT_NAME", NV128, false), ("UNIQUE_CONSTRAINT_CATALOG", NV128, true),
            ("UNIQUE_CONSTRAINT_SCHEMA", NV128, true), ("UNIQUE_CONSTRAINT_NAME", NV128, true),
            ("MATCH_OPTION", SqlType::VarChar(Some(7)), true),
            ("UPDATE_RULE", SqlType::VarChar(Some(11)), true),
            ("DELETE_RULE", SqlType::VarChar(Some(11)), true),
        ])),
        ("INFORMATION_SCHEMA", "CHECK_CONSTRAINTS") => Some(view("__view_info_check_constraints", &[
            ("CONSTRAINT_CATALOG", NV128, true), ("CONSTRAINT_SCHEMA", NV128, true),
            ("CONSTRAINT_NAME", NV128, false), ("CHECK_CLAUSE", NVMAX, true),
        ])),
        ("INFORMATION_SCHEMA", "PARAMETERS") => Some(view("__view_info_parameters", &[
            ("SPECIFIC_CATALOG", NV128, true), ("SPECIFIC_SCHEMA", NV128, true),
            ("SPECIFIC_NAME", NV128, false), ("ORDINAL_POSITION", INT, false),
            ("PARAMETER_MODE", SqlType::NVarChar(Some(10)), true),
            ("IS_RESULT", SqlType::NVarChar(Some(3)), true), ("PARAMETER_NAME", NV128, true),
            ("DATA_TYPE", NV128, true), ("CHARACTER_MAXIMUM_LENGTH", INT, true),
            ("NUMERIC_PRECISION", TINYINT, true), ("NUMERIC_SCALE", INT, true),
        ])),
        ("INFORMATION_SCHEMA", "DOMAINS") => Some(view("__view_info_domains", &[
            ("DOMAIN_CATALOG", NV128, true), ("DOMAIN_SCHEMA", NV128, true), ("DOMAIN_NAME", NV128, false),
            ("DATA_TYPE", NV128, true), ("CHARACTER_MAXIMUM_LENGTH", INT, true),
            ("CHARACTER_OCTET_LENGTH", INT, true), ("COLLATION_CATALOG", NV128, true),
            ("COLLATION_SCHEMA", NV128, true), ("COLLATION_NAME", NV128, true),
            ("CHARACTER_SET_CATALOG", NV128, true), ("CHARACTER_SET_SCHEMA", NV128, true),
            ("CHARACTER_SET_NAME", NV128, true), ("NUMERIC_PRECISION", TINYINT, true),
            ("NUMERIC_PRECISION_RADIX", SMALLINT, true), ("NUMERIC_SCALE", INT, true),
            ("DATETIME_PRECISION", SMALLINT, true), ("DOMAIN_DEFAULT", NV4000, true),
        ])),
        ("SYS", "CHANGE_TRACKING_DATABASES") => Some(view("__view_sys_change_tracking_databases", &[
            ("database_id", INT, false), ("is_auto_cleanup_on", BIT, false),
            ("retention_period", INT, false), ("retention_period_units", TINYINT, false),
            ("retention_period_units_desc", NV60, false), ("max_cleanup_version", BIGINT, false),
        ])),
        ("SYS", "CHANGE_TRACKING_TABLES") => Some(view("__view_sys_change_tracking_tables", &[
            ("object_id", INT, false), ("is_track_columns_updated_on", BIT, false),
            ("min_valid_version", BIGINT, false), ("begin_version", BIGINT, false),
            ("cleanup_version", BIGINT, false),
        ])),
        ("CDC", "CHANGE_TABLES") => Some(view("__view_cdc_change_tables", &[
            ("object_id", INT, false), ("source_object_id", INT, false), ("capture_instance", NV128, false),
            ("create_date", DT, false), ("supports_net_changes", BIT, false), ("role_name", NV128, true),
            ("start_lsn", SqlType::Binary(10), false),
        ])),
        ("SYS", "DM_DATABASE_ENCRYPTION_KEYS") => Some(view("__view_sys_dm_database_encryption_keys", &[
            ("database_id", INT, false), ("database_name", NV128, false), ("encryption_state", INT, false),
            ("key_algorithm", NV128, false), ("key_length", INT, false), ("encryptor_name", NV128, false),
            ("create_date", DT, false),
        ])),
        ("SYS", "CERTIFICATES") => Some(view("__view_sys_certificates", &[
            ("name", NV128, false), ("certificate_id", INT, false), ("principal_id", INT, true),
            ("pvt_key_encryption_type", CH2, false), ("pvt_key_encryption_type_desc", NV60, true),
            ("is_active_for_begin_dialog", BIT, true), ("issuer_name", NV4000, true),
            ("cert_serial_number", NV64, true), ("sid", VB85, true), ("string_sid", NV128, true),
            ("subject", NV4000, false), ("expiry_date", DT, false), ("start_date", DT, false),
            ("thumbprint", SqlType::VarBinary(Some(32)), false), ("attested_by", NV260, true),
            ("pvt_key_last_backup_date", DT, true), ("key_length", INT, true),
        ])),
        ("SYS", "ASSEMBLIES") => Some(view("__view_sys_assemblies", &[
            ("name", NV128, false), ("principal_id", INT, true), ("assembly_id", INT, false),
            ("clr_name", NV4000, true), ("permission_set", TINYINT, true),
            ("permission_set_desc", NV60, true), ("is_visible", BIT, false), ("create_date", DT, false),
            ("modify_date", DT, false), ("is_user_defined", BIT, true),
        ])),
        ("SYS", "SYMMETRIC_KEYS") => Some(view("__view_sys_symmetric_keys", &[
            ("symmetric_key_id", INT, false), ("name", NV128, false), ("key_length", INT, false),
            ("key_algorithm", SqlType::Char(16), false), ("create_date", DT, false),
            ("key_guid", GUID, false), ("algorithm_desc", NV60, false),
        ])),
        ("SYS", "COLUMN_MASTER_KEYS") => Some(view("__view_sys_column_master_keys", &[
            ("column_master_key_id", INT, false), ("name", NV128, false),
            ("key_store_provider_name", NV128, false), ("key_path", NV4000, false),
            ("create_date", DT, false),
        ])),
        ("SYS", "COLUMN_ENCRYPTION_KEYS") => Some(view("__view_sys_column_encryption_keys", &[
            ("column_encryption_key_id", INT, false), ("name", NV128, false), ("create_date", DT, false),
        ])),
        ("SYS", "COLUMN_ENCRYPTION_KEY_VALUES") => Some(view("__view_sys_column_encryption_key_values", &[
            ("column_encryption_key_id", INT, false), ("column_master_key_id", INT, false),
            ("encrypted_value", SqlType::VarBinary(Some(8000)), false),
            ("encryption_algorithm_name", NV128, false),
        ])),
        ("SYS", "QUERY_STORE_QUERY_TEXT") => Some(view("__view_sys_query_store_query_text", &[
            ("query_text_id", BIGINT, false), ("query_sql_text", NVMAX, false),
        ])),
        ("SYS", "QUERY_STORE_QUERY") => Some(view("__view_sys_query_store_query", &[
            ("query_id", BIGINT, false), ("query_text_id", BIGINT, false), ("object_id", INT, false),
            ("count_compiles", BIGINT, false), ("last_execution_time", SqlType::DateTime2(7), false),
        ])),
        ("SYS", "QUERY_STORE_PLAN") => Some(view("__view_sys_query_store_plan", &[
            ("plan_id", BIGINT, false), ("query_id", BIGINT, false), ("query_plan", NVMAX, false),
            ("is_forced_plan", BIT, false), ("last_execution_time", SqlType::DateTime2(7), false),
        ])),
        ("SYS", "QUERY_STORE_RUNTIME_STATS") => Some(view("__view_sys_query_store_runtime_stats", &[
            ("runtime_stats_id", BIGINT, false), ("plan_id", BIGINT, false),
            ("count_executions", BIGINT, false), ("avg_duration", FLOAT, false),
            ("last_duration", FLOAT, false), ("avg_logical_io_reads", FLOAT, false),
            ("last_execution_time", SqlType::DateTime2(7), false),
        ])),
        ("SYS", "SERVERS") => Some(view("__view_sys_servers", &[
            ("server_id", INT, false), ("name", NV128, false), ("product", NV128, false),
            ("provider", NV128, false), ("data_source", NV4000, true), ("catalog", NV128, true),
            ("is_linked", BIT, false), ("is_data_access_enabled", BIT, false),
        ])),
        ("SYS", "SQL_DEPENDENCIES") => Some(view("__view_sys_sql_dependencies", &[
            ("class", TINYINT, false), ("class_desc", NV60, true), ("object_id", INT, false),
            ("column_id", INT, false), ("referenced_major_id", INT, false),
            ("referenced_minor_id", INT, false), ("is_selected", BIT, false), ("is_updated", BIT, false),
            ("is_select_all", BIT, false),
        ])),
        ("SYS", "SQL_EXPRESSION_DEPENDENCIES") => Some(view("__view_sys_sql_expression_dependencies", &[
            ("referencing_id", INT, false), ("referencing_minor_id", INT, false),
            ("referencing_class", TINYINT, false), ("referencing_class_desc", NV60, true),
            ("is_schema_bound_reference", BIT, false), ("referenced_class", TINYINT, true),
            ("referenced_class_desc", NV60, true), ("referenced_server_name", NV128, true),
            ("referenced_database_name", NV128, true), ("referenced_schema_name", NV128, true),
            ("referenced_entity_name", NV128, false), ("referenced_id", INT, true),
            ("referenced_minor_id", INT, true), ("is_caller_dependent", BIT, false),
            ("is_ambiguous", BIT, false),
        ])),
        ("SYS", "DATA_SPACES") => Some(view("__view_sys_data_spaces", &[
            ("data_space_id", INT, false), ("name", NV128, false), ("type", CH2, false),
            ("type_desc", NV60, true), ("is_default", BIT, false), ("is_system", BIT, false),
        ])),
        ("SYS", "MESSAGES") => Some(view("__view_sys_messages", &[
            ("message_id", INT, false), ("language_id", SMALLINT, false), ("severity", TINYINT, true),
            ("is_event_logged", BIT, false), ("text", SqlType::NVarChar(Some(2048)), false),
        ])),
        ("SYS", "SYSMESSAGES") => Some(view("__view_sys_sysmessages", &[
            ("error", INT, false), ("severity", TINYINT, true), ("dlevel", SMALLINT, true),
            ("description", SqlType::NVarChar(Some(255)), true), ("msglangid", SMALLINT, false),
        ])),
        ("SYS", "SYSCONFIGURES") | ("SYS", "SYSCURCONFIGS") => Some(view("__view_sys_sysconfigures", &[
            ("config", SMALLINT, false), ("value", INT, false),
            ("comment", SqlType::NVarChar(Some(255)), false), ("status", SMALLINT, false),
        ])),
        ("SYS", "SYSUSERS") => Some(view("__view_sys_sysusers", &[
            ("uid", SMALLINT, false), ("status", SMALLINT, true), ("name", NV128, false),
            ("sid", VB85, true), ("roles", SqlType::VarBinary(Some(2048)), true), ("createdate", DT, false),
            ("updatedate", DT, false), ("islogin", INT, true), ("issqlrole", INT, true),
            ("issqluser", INT, true),
        ])),
        ("SYS", "SYSLOGINS") => Some(view("__view_sys_syslogins", &[
            ("sid", VB85, true), ("status", SMALLINT, true), ("createdate", DT, false),
            ("updatedate", DT, false), ("name", NV128, false), ("dbname", NV128, true),
            ("language", NV128, true), ("sysadmin", INT, true), ("securityadmin", INT, true),
            ("serveradmin", INT, true), ("setupadmin", INT, true), ("processadmin", INT, true),
            ("diskadmin", INT, true), ("dbcreator", INT, true), ("bulkadmin", INT, true),
            ("loginname", NV128, false),
        ])),
        ("SYS", "SYSMEMBERS") => Some(view("__view_sys_sysmembers", &[
            ("groupuid", SMALLINT, false), ("memberuid", SMALLINT, false),
        ])),
        ("SYS", "SERVER_PERMISSIONS") => Some(view("__view_sys_server_permissions", &[
            ("class_desc", NV60, true), ("major_id", INT, false), ("minor_id", INT, false),
            ("grantee_principal_id", INT, false), ("grantor_principal_id", INT, false),
            ("type", SqlType::Char(4), false), ("permission_name", NV128, true), ("state", CH1, false),
            ("state_desc", NV60, true),
        ])),
        ("SYS", "SERVER_ROLE_MEMBERS") => Some(view("__view_sys_server_role_members", &[
            ("role_principal_id", INT, false), ("member_principal_id", INT, false),
        ])),
        ("SYS", "STATS_COLUMNS") => Some(view("__view_sys_stats_columns", &[
            ("object_id", INT, false), ("stats_id", INT, false), ("stats_column_id", INT, false),
            ("column_id", INT, false),
        ])),
        ("SYS", "ALL_PARAMETERS") => Some(view("__view_sys_all_parameters", &[
            ("object_id", INT, false), ("name", NV128, true), ("parameter_id", INT, false),
            ("system_type_id", TINYINT, false), ("user_type_id", INT, false),
            ("max_length", SMALLINT, false), ("precision", TINYINT, false), ("scale", TINYINT, false),
            ("is_output", BIT, false), ("is_cursor_ref", BIT, false), ("has_default_value", BIT, false),
            ("is_xml_document", BIT, false), ("default_value", SqlType::SqlVariant, true),
            ("xml_collection_id", INT, false), ("is_readonly", BIT, false), ("is_nullable", BIT, true),
            ("encryption_type", INT, true), ("encryption_type_desc", NV64, true),
            ("encryption_algorithm_name", NV128, true), ("column_encryption_key_id", INT, true),
            ("column_encryption_key_database_name", NV128, true),
        ])),
        ("SYS", "SYSTEM_VIEWS") => Some(view("__view_sys_system_views", &[
            ("name", NV128, false), ("object_id", INT, false), ("schema_id", INT, false),
            ("parent_object_id", INT, false), ("type", CH2, false), ("type_desc", NV60, true),
        ])),
        ("SYS", "SYSTEM_SQL_MODULES") => Some(view("__view_sys_system_sql_modules", &[
            ("object_id", INT, false), ("definition", NVMAX, true), ("uses_ansi_nulls", BIT, true),
            ("uses_quoted_identifier", BIT, true), ("is_schema_bound", BIT, true),
            ("uses_database_collation", BIT, true), ("is_recompiled", BIT, true),
            ("null_on_null_input", BIT, true), ("execute_as_principal_id", INT, true),
            ("uses_native_compilation", BIT, true),
        ])),
        ("SYS", "XML_SCHEMA_COLLECTIONS") => Some(view("__view_sys_xml_schema_collections", &[
            ("xml_collection_id", INT, false), ("schema_id", INT, false), ("principal_id", INT, true),
            ("name", NV128, false), ("create_date", DT, false), ("modify_date", DT, false),
        ])),
        ("SYS", "DM_TRAN_LOCKS") => Some(view("__view_sys_dm_tran_locks", &[
            ("resource_type", NV60, false), ("resource_database_id", INT, false),
            ("resource_associated_entity_id", BIGINT, false), ("resource_description", NV256, false),
            ("request_mode", NV60, false), ("request_type", NV60, false), ("request_status", NV60, false),
            ("request_session_id", INT, false),
        ])),
        ("SYS", "DM_OS_SYS_INFO") => Some(view("__view_sys_dm_os_sys_info", &[
            ("cpu_count", INT, false), ("hyperthread_ratio", INT, false),
            ("physical_memory_kb", BIGINT, false), ("virtual_memory_kb", BIGINT, false),
            ("max_workers_count", INT, false), ("scheduler_count", INT, false),
        ])),
        ("SYS", "DM_OS_HOST_INFO") => Some(view("__view_sys_dm_os_host_info", &[
            ("host_platform", NV256, false), ("host_distribution", NV256, false),
            ("host_release", NV256, false), ("host_service_pack_level", NV256, false),
            ("host_sku", INT, true), ("os_language_version", INT, false),
        ])),
        ("SYS", "DM_DB_PARTITION_STATS") => Some(view("__view_sys_dm_db_partition_stats", &[
            ("partition_id", BIGINT, true), ("object_id", INT, false), ("index_id", INT, false),
            ("partition_number", INT, false), ("row_count", BIGINT, false),
            ("in_row_data_page_count", BIGINT, false), ("used_page_count", BIGINT, false),
            ("reserved_page_count", BIGINT, false),
        ])),
        ("SYS", "DM_HADR_DATABASE_REPLICA_STATES") => Some(view("__view_sys_dm_hadr_database_replica_states", &[
            ("database_id", INT, false), ("is_local", BIT, false), ("synchronization_state", TINYINT, false),
            ("synchronization_state_desc", NV60, false), ("synchronization_health", TINYINT, false),
            ("synchronization_health_desc", NV60, false), ("is_primary_replica", BIT, false),
        ])),
        ("INFORMATION_SCHEMA", "TABLE_PRIVILEGES") => Some(view("__view_info_table_privileges", &[
            ("GRANTOR", NV128, true), ("GRANTEE", NV128, true), ("TABLE_CATALOG", NV128, true),
            ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
            ("PRIVILEGE_TYPE", SqlType::VarChar(Some(10)), true),
            ("IS_GRANTABLE", SqlType::VarChar(Some(3)), true),
        ])),
        ("INFORMATION_SCHEMA", "COLUMN_PRIVILEGES") => Some(view("__view_info_column_privileges", &[
            ("GRANTOR", NV128, true), ("GRANTEE", NV128, true), ("TABLE_CATALOG", NV128, true),
            ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false), ("COLUMN_NAME", NV128, false),
            ("PRIVILEGE_TYPE", SqlType::VarChar(Some(10)), true),
            ("IS_GRANTABLE", SqlType::VarChar(Some(3)), true),
        ])),
        ("INFORMATION_SCHEMA", "ROUTINE_COLUMNS") => Some(view("__view_info_routine_columns", &[
            ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
            ("COLUMN_NAME", NV128, false), ("ORDINAL_POSITION", INT, false), ("DATA_TYPE", NV128, true),
        ])),
        ("INFORMATION_SCHEMA", "VIEW_TABLE_USAGE") => Some(view("__view_info_view_table_usage", &[
            ("VIEW_CATALOG", NV128, true), ("VIEW_SCHEMA", NV128, true), ("VIEW_NAME", NV128, false),
            ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
        ])),
        ("INFORMATION_SCHEMA", "VIEW_COLUMN_USAGE") => Some(view("__view_info_view_column_usage", &[
            ("VIEW_CATALOG", NV128, true), ("VIEW_SCHEMA", NV128, true), ("VIEW_NAME", NV128, false),
            ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
            ("COLUMN_NAME", NV128, false),
        ])),
        ("INFORMATION_SCHEMA", "CONSTRAINT_TABLE_USAGE") => Some(view("__view_info_constraint_table_usage", &[
            ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
            ("CONSTRAINT_CATALOG", NV128, true), ("CONSTRAINT_SCHEMA", NV128, true),
            ("CONSTRAINT_NAME", NV128, false),
        ])),
        ("INFORMATION_SCHEMA", "DOMAIN_CONSTRAINTS") => Some(view("__view_info_domain_constraints", &[
            ("CONSTRAINT_CATALOG", NV128, true), ("CONSTRAINT_SCHEMA", NV128, true),
            ("CONSTRAINT_NAME", NV128, false), ("DOMAIN_CATALOG", NV128, true),
            ("DOMAIN_SCHEMA", NV128, true), ("DOMAIN_NAME", NV128, false),
            ("IS_DEFERRABLE", SqlType::VarChar(Some(2)), false),
            ("INITIALLY_DEFERRED", SqlType::VarChar(Some(2)), false),
        ])),
        ("INFORMATION_SCHEMA", "SEQUENCES") => Some(view("__view_info_sequences", &[
            ("SEQUENCE_CATALOG", NV128, true), ("SEQUENCE_SCHEMA", NV128, true),
            ("SEQUENCE_NAME", NV128, false), ("DATA_TYPE", NV128, true),
            ("NUMERIC_PRECISION", SMALLINT, true), ("NUMERIC_PRECISION_RADIX", SMALLINT, true),
            ("NUMERIC_SCALE", INT, true), ("START_VALUE", NV128, true), ("MINIMUM_VALUE", NV128, true),
            ("MAXIMUM_VALUE", NV128, true), ("INCREMENT", NV128, true), ("CYCLE_OPTION", INT, false),
        ])),
        ("INFORMATION_SCHEMA", "COLUMN_DOMAIN_USAGE") => Some(view("__view_info_column_domain_usage", &[
            ("DOMAIN_CATALOG", NV128, true), ("DOMAIN_SCHEMA", NV128, true), ("DOMAIN_NAME", NV128, false),
            ("TABLE_CATALOG", NV128, true), ("TABLE_SCHEMA", NV128, true), ("TABLE_NAME", NV128, false),
            ("COLUMN_NAME", NV128, false),
        ])),
        ("SYS", "ASYMMETRIC_KEYS") => Some(view("__view_sys_asymmetric_keys", &[
            ("name", NV128, false), ("principal_id", INT, false), ("asymmetric_key_id", INT, false),
            ("pvt_key_encryption_type", CH2, false), ("pvt_key_encryption_type_desc", NV60, true),
            ("thumbprint", SqlType::VarBinary(Some(32)), false), ("algorithm", CH2, false),
            ("algorithm_desc", NV60, false), ("key_length", INT, false),
            ("public_key", SqlType::VarBinary(Some(8000)), false), ("create_date", DT, false),
        ])),
        ("SYS", "CREDENTIALS") => Some(view("__view_sys_credentials", &[
            ("credential_id", INT, false), ("name", NV128, false), ("credential_identity", NV4000, true),
            ("create_date", DT, true), ("modify_date", DT, true),
            ("target_type", SqlType::NVarChar(Some(100)), true), ("target_id", INT, true),
        ])),
        ("SYS", "ENDPOINTS") => Some(view("__view_sys_endpoints", &[
            ("name", NV128, false), ("endpoint_id", INT, false), ("principal_id", INT, false),
            ("protocol", TINYINT, false), ("protocol_desc", NV60, true), ("type", TINYINT, false),
            ("type_desc", NV60, true), ("state", TINYINT, false), ("state_desc", NV60, true),
            ("is_admin_endpoint", BIT, false),
        ])),
        ("SYS", "EVENTS") => Some(view("__view_sys_events", &[
            ("object_id", INT, false), ("type", INT, false), ("type_desc", NV60, false),
            ("is_trigger_event", BIT, false), ("event_group_type", INT, true),
            ("event_group_type_desc", NV60, true),
        ])),
        ("SYS", "HASH_INDEXES") => Some(view("__view_sys_hash_indexes", &[
            ("object_id", INT, false), ("name", NV128, true), ("index_id", INT, false),
            ("type", TINYINT, false), ("type_desc", NV60, true), ("is_unique", BIT, false),
            ("data_space_id", INT, false), ("ignore_dup_key", BIT, false), ("is_primary_key", BIT, false),
            ("is_unique_constraint", BIT, false), ("fill_factor", TINYINT, false), ("is_padded", BIT, false),
            ("is_disabled", BIT, false), ("bucket_count", INT, false),
        ])),
        ("SYS", "LINKED_LOGINS") => Some(view("__view_sys_linked_logins", &[
            ("server_id", INT, false), ("local_principal_id", INT, false),
            ("uses_self_credential", BIT, false), ("remote_name", NV128, true), ("modify_date", DT, true),
        ])),
        ("SYS", "LOGIN_TOKEN") => Some(view("__view_sys_login_token", &[
            ("principal_id", INT, false), ("sid", VB85, true), ("name", NV128, false),
            ("type", NV128, false), ("usage", NV128, false),
        ])),
        ("SYS", "PARTITION_PARAMETERS") => Some(view("__view_sys_partition_parameters", &[
            ("function_id", INT, false), ("parameter_id", INT, false), ("system_type_id", TINYINT, false),
            ("user_type_id", INT, false), ("max_length", SMALLINT, false), ("precision", TINYINT, false),
            ("scale", TINYINT, false), ("collation_name", NV128, true),
        ])),
        ("SYS", "PLAN_GUIDES") => Some(view("__view_sys_plan_guides", &[
            ("plan_guide_id", INT, false), ("name", NV128, false), ("create_date", DT, true),
            ("modify_date", DT, true), ("is_disabled", BIT, false), ("query_text", NVMAX, true),
            ("scope_type", TINYINT, false), ("scope_type_desc", NV60, true), ("scope_type_id", INT, true),
            ("scope_batch", NVMAX, true), ("parameters", NVMAX, true), ("hints", NVMAX, true),
        ])),
        ("SYS", "SPATIAL_INDEXES") => Some(view("__view_sys_spatial_indexes", &[
            ("object_id", INT, false), ("name", NV128, false), ("index_id", INT, false),
            ("type", TINYINT, false), ("type_desc", NV60, false), ("is_unique", BIT, false),
            ("data_space_id", INT, false), ("spatial_index_type", INT, false),
            ("spatial_index_type_desc", NV60, false), ("tessellation_scheme", NV128, false),
        ])),
        ("SYS", "SPATIAL_INDEX_TESSELLATIONS") => Some(view("__view_sys_spatial_index_tessellations", &[
            ("object_id", INT, false), ("index_id", INT, false), ("tessellation_scheme", NV128, false),
            ("bounding_box_xmin", FLOAT, true), ("bounding_box_ymin", FLOAT, true),
            ("bounding_box_xmax", FLOAT, true), ("bounding_box_ymax", FLOAT, true),
            ("cells_per_object", INT, true),
        ])),
        ("SYS", "XML_INDEXES") => Some(view("__view_sys_xml_indexes", &[
            ("object_id", INT, false), ("name", NV128, true), ("index_id", INT, false),
            ("type", TINYINT, false), ("type_desc", NV60, true), ("is_unique", BIT, false),
            ("data_space_id", INT, false), ("is_disabled", BIT, false), ("secondary_type", CH1, true),
            ("secondary_type_desc", NV60, true),
        ])),
        ("SYS", "SYSCOLUMNS") | ("DBO", "SYSCOLUMNS") => Some(view("__view_sys_syscolumns", &[
            ("name", NV128, false), ("id", INT, false), ("xtype", TINYINT, false),
            ("typestat", TINYINT, false), ("xusertype", SMALLINT, true), ("length", SMALLINT, false),
            ("xprec", TINYINT, false), ("xscale", TINYINT, false), ("colid", SMALLINT, false),
            ("xoffset", SMALLINT, false), ("colstat", SMALLINT, false), ("cdefault", INT, false),
            ("domain", INT, false), ("colorder", SMALLINT, false), ("isnullable", INT, false),
        ])),
        ("SYS", "SYSFOREIGNKEYS") | ("DBO", "SYSFOREIGNKEYS") => Some(view("__view_sys_sysforeignkeys", &[
            ("constid", INT, false), ("fkeyid", INT, false), ("rkeyid", INT, false),
            ("fkey", SMALLINT, false), ("rkey", SMALLINT, false), ("keyno", SMALLINT, false),
        ])),
        ("SYS", "SYSINDEXES") | ("DBO", "SYSINDEXES") => Some(view("__view_sys_sysindexes", &[
            ("id", INT, false), ("status", INT, true), ("indid", SMALLINT, false),
            ("minlen", SMALLINT, false), ("keycnt", SMALLINT, false), ("groupid", SMALLINT, true),
            ("dpages", INT, false), ("reserved", INT, false), ("used", INT, false),
            ("rowcnt", BIGINT, false), ("rowmodctr", INT, false), ("name", NV128, true),
        ])),
        ("SYS", "SYSTYPES") | ("DBO", "SYSTYPES") => Some(view("__view_sys_systypes", &[
            ("name", NV128, false), ("xtype", TINYINT, false), ("status", TINYINT, false),
            ("xusertype", SMALLINT, true), ("length", SMALLINT, false), ("xprec", TINYINT, false),
            ("xscale", TINYINT, false), ("tdefault", INT, false), ("domain", INT, false),
            ("uid", SMALLINT, true), ("usertype", SMALLINT, true), ("allownulls", BIT, false),
            ("type", TINYINT, false),
        ])),
        ("SYS", "SYSCHARSETS") | ("DBO", "SYSCHARSETS") => Some(view("__view_sys_syscharsets", &[
            ("type", SMALLINT, false), ("id", TINYINT, false), ("csid", TINYINT, false),
            ("status", SMALLINT, false), ("name", NV128, true),
            ("description", SqlType::NVarChar(Some(255)), true),
            ("binarydefinition", SqlType::VarBinary(Some(6000)), true), ("definition", VBMAX, true),
        ])),
        ("SYS", "FULLTEXT_INDEX_COLUMNS") => Some(view("__view_sys_fulltext_index_columns", &[
            ("object_id", INT, false), ("column_id", INT, false), ("type_column_id", INT, true),
            ("language_id", INT, false), ("statistical_semantics", INT, false),
        ])),
        ("SYS", "FULLTEXT_LANGUAGES") => Some(view("__view_sys_fulltext_languages", &[
            ("lcid", INT, false), ("name", NV128, false),
        ])),
        ("SYS", "FULLTEXT_STOPLISTS") => Some(view("__view_sys_fulltext_stoplists", &[
            ("stoplist_id", INT, false), ("name", NV128, false), ("create_date", DT, true),
            ("modify_date", DT, true), ("principal_id", INT, false),
        ])),
        ("SYS", "NUMBERED_PROCEDURES") => Some(view("__view_sys_numbered_procedures", &[
            ("object_id", INT, false), ("procedure_number", SMALLINT, false), ("definition", NVMAX, true),
        ])),
        ("SYS", "USER_TOKEN") => Some(view("__view_sys_user_token", &[
            ("principal_id", INT, false), ("sid", VB85, true), ("name", NV128, false),
            ("type", NV128, false), ("usage", NV128, false),
        ])),
        ("SYS", "AVAILABILITY_GROUPS") => Some(view("__view_sys_availability_groups", &[
            ("group_id", GUID, true), ("name", NV128, true), ("failure_condition_level", INT, false),
            ("health_check_timeout", INT, false), ("automated_backup_preference", TINYINT, false),
            ("automated_backup_preference_desc", NV60, true),
        ])),
        ("SYS", "AVAILABILITY_REPLICAS") => Some(view("__view_sys_availability_replicas", &[
            ("replica_id", GUID, true), ("group_id", GUID, true), ("replica_metadata_id", INT, false),
            ("replica_server_name", NV256, true), ("availability_mode", TINYINT, false),
            ("availability_mode_desc", NV60, true), ("failover_mode", TINYINT, false),
            ("failover_mode_desc", NV60, true),
        ])),
        ("SYS", "DATABASE_MIRRORING") => Some(view("__view_sys_database_mirroring", &[
            ("database_id", INT, false), ("mirroring_guid", GUID, true), ("mirroring_state", TINYINT, true),
            ("mirroring_state_desc", NV60, true), ("mirroring_role", TINYINT, true),
            ("mirroring_role_desc", NV60, true), ("mirroring_role_sequence", INT, true),
            ("mirroring_safety_level", TINYINT, true), ("mirroring_safety_level_desc", NV60, true),
            ("mirroring_safety_sequence", INT, true), ("mirroring_partner_name", NV128, true),
            ("mirroring_partner_instance", NV128, true), ("mirroring_witness_name", NV128, true),
            ("mirroring_witness_state", TINYINT, true), ("mirroring_witness_state_desc", NV60, true),
            ("mirroring_failover_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
            ("mirroring_connection_timeout", INT, true), ("mirroring_redo_queue", INT, true),
            ("mirroring_redo_queue_type", NV60, true),
            ("mirroring_end_of_log_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
            ("mirroring_replication_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
        ])),
        ("SYS", "DATABASE_RECOVERY_STATUS") => Some(view("__view_sys_database_recovery_status", &[
            ("database_id", INT, false), ("database_guid", GUID, true), ("family_guid", GUID, true),
            ("last_log_backup_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
            ("recovery_fork_guid", GUID, true),
            ("fork_point_lsn", SqlType::Decimal { precision: 25, scale: 0 }, true),
        ])),
        ("SYS", "DESTINATION_DATA_SPACES") => Some(view("__view_sys_destination_data_spaces", &[
            ("partition_scheme_id", INT, false), ("destination_id", INT, false),
            ("data_space_id", INT, false),
        ])),
        ("SYS", "DM_HADR_CLUSTER") => Some(view("__view_sys_dm_hadr_cluster", &[
            ("cluster_name", NV128, false), ("quorum_type", TINYINT, false),
            ("quorum_type_desc", SqlType::NVarChar(Some(50)), false), ("quorum_state", TINYINT, false),
            ("quorum_state_desc", SqlType::NVarChar(Some(50)), false),
        ])),
        ("SYS", "ASSEMBLY_MODULES") => Some(view("__view_sys_assembly_modules", &[
            ("object_id", INT, false), ("assembly_id", INT, false), ("assembly_class", NV128, false),
            ("assembly_method", NV128, false), ("null_on_null_input", BIT, false),
            ("execute_as_principal_id", INT, true),
        ])),
        ("SYS", "ASSEMBLY_TYPES") => Some(view("__view_sys_assembly_types", &[
            ("name", NV128, false), ("system_type_id", TINYINT, false), ("user_type_id", INT, false),
            ("schema_id", INT, false), ("principal_id", INT, true), ("max_length", SMALLINT, false),
            ("precision", TINYINT, false), ("scale", TINYINT, false), ("collation_name", NV128, true),
            ("is_nullable", BIT, true), ("is_user_defined", BIT, false), ("is_assembly_type", BIT, false),
            ("default_object_id", INT, false), ("rule_object_id", INT, false), ("assembly_id", INT, false),
            ("assembly_class", NV128, true), ("is_binary_ordered", BIT, true),
            ("is_fixed_length", BIT, true), ("prog_id", SqlType::NVarChar(Some(40)), true),
            ("assembly_qualified_name", NV4000, true), ("is_table_type", BIT, false),
        ])),
        ("SYS", "DATABASE_FILESTREAM_OPTIONS") => Some(view("__view_sys_database_filestream_options", &[
            ("database_id", INT, false), ("directory_name", SqlType::NVarChar(Some(255)), true),
            ("non_transacted_access", TINYINT, false), ("non_transacted_access_desc", NV60, false),
        ])),
        ("SYS", "FILETABLES") => Some(view("__view_sys_filetables", &[
            ("object_id", INT, false), ("is_enabled", BIT, false),
            ("directory_name", SqlType::VarChar(Some(255)), false), ("filename_collation_id", INT, false),
            ("filename_collation_name", NV128, true),
        ])),
        ("SYS", "FILETABLE_SYSTEM_DEFINED_OBJECTS") => Some(view("__view_sys_filetable_system_defined_objects", &[
            ("object_id", INT, false), ("parent_object_id", INT, false),
        ])),
        ("SYS", "REGISTERED_SEARCH_PROPERTY_LISTS") => Some(view("__view_sys_registered_search_property_lists", &[
            ("property_list_id", INT, false), ("name", NV128, false), ("create_date", DT, true),
            ("modify_date", DT, true), ("principal_id", INT, true),
        ])),
        ("SYS", "SELECTIVE_XML_INDEX_PATHS") => Some(view("__view_sys_selective_xml_index_paths", &[
            ("object_id", INT, false), ("index_id", INT, false), ("path_id", INT, false),
            ("path", NV4000, true), ("name", NV128, true), ("path_type", TINYINT, true),
            ("path_type_desc", NV60, true), ("xml_component_id", INT, true),
            ("xquery_type_description", NV4000, true), ("is_xquery_type_inferred", BIT, true),
            ("xquery_max_length", SMALLINT, true), ("is_xquery_max_length_inferred", BIT, true),
            ("is_node", BIT, true),
        ])),
        _ => None,
    }
}
