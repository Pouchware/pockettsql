//! The procedures of change data capture. The server has an agent that reads
//! the transaction log some seconds later. Here the end of a transaction
//! writes the change tables, so `sp_cdc_scan` has nothing to do.
use pockettsql_binder::ddl::capture::drop_capture;
use pockettsql_catalog::change_capture::{self, Capture, CapturedColumn, WriteMode};

use pockettsql_parser::BinaryOp;

use super::*;

const TABLES: &str = "
CREATE TABLE cdc.captured_columns(object_id int NOT NULL, column_name sysname NOT NULL, column_id int NULL, column_type sysname NOT NULL,
    column_ordinal int NOT NULL, is_computed bit NULL, masking_function nvarchar(4000) NULL,
    CONSTRAINT captured_columns_clustered_idx PRIMARY KEY CLUSTERED(object_id, column_ordinal));
CREATE TABLE cdc.change_tables(object_id int NOT NULL, version int NULL, source_object_id int NULL, capture_instance sysname NOT NULL,
    start_lsn binary(10) NULL, end_lsn binary(10) NULL, supports_net_changes bit NULL, has_drop_pending bit NULL, role_name sysname NULL,
    index_name sysname NULL, filegroup_name sysname NULL, create_date datetime NULL, partition_switch bit NOT NULL DEFAULT 0,
    CONSTRAINT change_tables_clustered_idx PRIMARY KEY CLUSTERED(object_id));
CREATE UNIQUE NONCLUSTERED INDEX change_tables_unique_idx ON cdc.change_tables(capture_instance);
CREATE NONCLUSTERED INDEX source_object_id_idx ON cdc.change_tables(source_object_id);
CREATE TABLE cdc.ddl_history(source_object_id int NULL, object_id int NOT NULL, required_column_update bit NULL, ddl_command nvarchar(max) NULL,
    ddl_lsn binary(10) NOT NULL, ddl_time datetime NULL, CONSTRAINT ddl_history_clustered_idx PRIMARY KEY CLUSTERED(object_id, ddl_lsn));
CREATE TABLE cdc.index_columns(object_id int NOT NULL, column_name sysname NOT NULL, index_ordinal tinyint NOT NULL, column_id int NOT NULL,
    CONSTRAINT index_columns_clustered_idx PRIMARY KEY CLUSTERED(object_id, index_ordinal));
CREATE TABLE cdc.lsn_time_mapping(start_lsn binary(10) NOT NULL, tran_begin_time datetime NULL, tran_end_time datetime NULL,
    tran_id varbinary(10) NULL, tran_begin_lsn binary(10) NULL, CONSTRAINT lsn_time_mapping_clustered_idx PRIMARY KEY CLUSTERED(start_lsn));
CREATE NONCLUSTERED INDEX lsn_time_mapping_nonunique_idx ON cdc.lsn_time_mapping(tran_end_time);
CREATE TABLE dbo.systranschemas(tabid int NOT NULL, startlsn binary(10) NOT NULL, endlsn binary(10) NOT NULL, typeid int NOT NULL);";

const HELP: &str = "
SELECT OBJECT_SCHEMA_NAME(c.source_object_id) AS source_schema, OBJECT_NAME(c.source_object_id) AS source_table, c.capture_instance,
    c.object_id, c.source_object_id, c.start_lsn, c.end_lsn, c.supports_net_changes, c.has_drop_pending, c.role_name, c.index_name,
    c.filegroup_name, c.create_date,
    CAST((SELECT STRING_AGG(CAST(QUOTENAME(i.column_name) AS nvarchar(max)), N', ') WITHIN GROUP(ORDER BY i.index_ordinal)
        FROM cdc.index_columns i WHERE i.object_id = c.object_id) AS nvarchar(max)) AS index_column_list,
    CAST((SELECT STRING_AGG(CAST(QUOTENAME(k.column_name) AS nvarchar(max)), N', ') WITHIN GROUP(ORDER BY k.column_ordinal)
        FROM cdc.captured_columns k WHERE k.object_id = c.object_id) AS nvarchar(max)) AS captured_column_list
FROM cdc.change_tables c";

const COLUMNS: &str = "
SELECT OBJECT_SCHEMA_NAME(c.source_object_id) AS source_schema, OBJECT_NAME(c.source_object_id) AS source_table, c.capture_instance,
    CAST(k.column_name AS sysname) AS column_name, k.column_id, k.column_ordinal, i.DATA_TYPE AS data_type,
    i.CHARACTER_MAXIMUM_LENGTH AS character_maximum_length, i.NUMERIC_PRECISION AS numeric_precision,
    i.NUMERIC_PRECISION_RADIX AS numeric_precision_radix, i.NUMERIC_SCALE AS numeric_scale, i.DATETIME_PRECISION AS datetime_precision
FROM cdc.change_tables c JOIN cdc.captured_columns k ON k.object_id = c.object_id
LEFT JOIN INFORMATION_SCHEMA.COLUMNS i ON i.TABLE_SCHEMA = N'cdc' AND i.TABLE_NAME = OBJECT_NAME(c.object_id) AND i.COLUMN_NAME = k.column_name";

const HISTORY: &str = "
SELECT OBJECT_SCHEMA_NAME(c.source_object_id) AS source_schema, OBJECT_NAME(c.source_object_id) AS source_table, c.capture_instance,
    h.required_column_update, h.ddl_command, h.ddl_lsn, h.ddl_time
FROM cdc.change_tables c JOIN cdc.ddl_history h ON h.object_id = c.object_id";

fn text(value: &str) -> String {
    format!("N'{}'", value.replace('\'', "''"))
}

fn bracket(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

fn optional(value: Option<&str>) -> String {
    value.map_or_else(|| "NULL".to_owned(), text)
}

fn binary(bytes: &[u8]) -> String {
    bytes.iter().fold("0x".to_owned(), |text, byte| text + &format!("{byte:02X}"))
}

/// The names of a list like `a, [b c]`. None if the list has a mistake.
fn column_names(list: &str) -> Option<Vec<String>> {
    let mut names = Vec::new();
    let mut rest = list.trim();
    loop {
        let (name, after) = if let Some(quoted) = rest.strip_prefix('[') {
            let mut name = String::new();
            let mut chars = quoted.char_indices().peekable();
            let end = loop {
                match chars.next()? {
                    (_, ']') if chars.peek().is_some_and(|(_, c)| *c == ']') => { chars.next(); name.push(']'); }
                    (at, ']') => break at + 1,
                    (_, c) => name.push(c),
                }
            };
            (name, &quoted[end..])
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            (rest[..end].trim().to_owned(), &rest[end..])
        };
        if name.is_empty() { return None }
        names.push(name);
        let after = after.trim_start();
        if after.is_empty() { return Some(names) }
        rest = after.strip_prefix(',')?.trim_start();
    }
}

/// The parameters of a procedure. The first ones are required.
struct Arguments<'a> {
    procedure: &'a str,
    names: &'static [&'static str],
    params: &'a [RpcParam],
}

impl<'a> Arguments<'a> {
    fn new(procedure: &'a str, names: &'static [&'static str], required: usize, params: &'a [RpcParam]) -> Result<Self, SqlError> {
        let args = Self { procedure, names, params };
        for name in &names[..required] {
            if args.find(name).is_none_or(|param| param.use_default) {
                return Err(SqlError::new(201, 16, 4, format!(
                    "Procedure or function '{}' expects parameter '@{name}', which was not supplied.", args.procedure)));
            }
        }
        Ok(args)
    }

    fn find(&self, name: &str) -> Option<&'a RpcParam> {
        find_param(self.params, name, self.names.iter().position(|known| *known == name)?)
    }

    fn value(&self, name: &str) -> Option<&'a SqlValue> {
        self.find(name).map(|param| &param.value).filter(|value| !value.is_null())
    }

    fn text(&self, name: &str) -> Option<String> {
        self.value(name).map(SqlValue::to_display_string)
    }

    fn number(&self, name: &str) -> Result<Option<i64>, SqlError> {
        self.value(name).map_or(Ok(None), SqlValue::as_i64)
    }

    /// A text that must be there.
    fn name(&self, name: &str) -> Result<String, SqlError> {
        self.text(name).filter(|value| !value.is_empty()).ok_or_else(|| SqlError::new(22963, 16, 1, format!(
            "Parameter '@{name}' cannot be null or empty. Specify a value for the named parameter and retry the operation.")))
    }
}

/// An error of the procedure that does the work.
fn inside(line: i32, error: SqlError) -> SqlError {
    error.with_line(line).in_module(Some("sys.sp_cdc_enable_table_internal".into()))
}

fn missing_table(table: &str) -> SqlError {
    SqlError::new(22931, 16, 1, format!(
        "Source table '{table}' does not exist in the current database. Ensure that the correct database context is set. Specify a valid schema and table name for the database."))
}

impl Session {
    fn capture_disabled(&self) -> SqlError {
        SqlError::new(22901, 16, 1, format!(
            "The database '{}' is not enabled for Change Data Capture. Ensure that the correct database context is set and retry the operation. To report on the databases enabled for Change Data Capture, query the is_cdc_enabled column in the sys.databases catalog view.",
            self.current_db()))
    }

    /// Runs statements of a system procedure.
    fn run_internal(&mut self, sql: &str, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let batch = parse_batch(sql)?;
        let outer = std::mem::replace(&mut self.cold_mut().in_ddl_trigger, true);
        let result = self.exec_stmt_list(&batch.statements, outputs);
        self.cold_mut().in_ddl_trigger = outer;
        result.map(drop)
    }

    /// The result of a procedure that does not tell its number of rows.
    fn run_uncounted(&mut self, sql: &str, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let outer = std::mem::replace(&mut self.nocount, true);
        let result = self.run_internal(sql, outputs);
        self.nocount = outer;
        result
    }

    /// A procedure changes everything or nothing.
    fn capture_change(&mut self, change: impl FnOnce(&mut Self) -> Result<(), SqlError>) -> Result<(), SqlError> {
        let result = if self.transaction.depth() > 0 {
            if !self.transaction.storage_active() {
                self.materialize_tx_to_sqlite()?;
            }
            self.with_statement_boundary(true, change)
        } else {
            self.begin_tx()?;
            let result = self.materialize_tx_to_sqlite().and_then(|()| change(self)).and_then(|()| self.commit_tx());
            if result.is_err() && self.transaction.depth() > 0 {
                self.rollback_tx(None)?;
            }
            result
        };
        self.transaction.mark_write();
        self.invalidate_db_schema();
        result
    }

    fn ship(&self, condition: &str) -> Result<(), SqlError> {
        self.conn.execute_batch(&format!(
            "INSERT OR IGNORE INTO main.__sys_shipped SELECT object_id FROM main.__sys_{condition}")).map_err(|e| self.map_sqlite_err(e))
    }

    fn enable_capture(&mut self, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        if change_capture::is_enabled(&self.conn)? {
            outputs.push(ExecOutput::info(22905, 0, 1, format!(
                "Database '{}' is already enabled for Change Data Capture. Ensure that the correct database context is set, and retry the operation. To report on the databases enabled for Change Data Capture, query the is_cdc_enabled column in the sys.databases catalog view.",
                self.current_db())));
            return Ok(());
        }
        self.capture_change(|s| {
            let schema = pockettsql_catalog::schema::ensure_schema(&s.conn, "cdc")?;
            s.invalidate_db_schema();
            let out = &mut Vec::new();
            s.run_internal("CREATE USER cdc WITHOUT LOGIN WITH DEFAULT_SCHEMA = cdc", out)?;
            s.run_internal(TABLES, out)?;
            for (kind, columns) in [("all", "0 AS [__$start_lsn], 0 AS [__$seqval], 0 AS [__$operation], 0 AS [__$update_mask]"),
                ("net", "0 AS [__$start_lsn], 0 AS [__$operation], 0 AS [__$update_mask]")]
            {
                for suffix in ["...", " ... "] {
                    s.run_internal(&format!(
                        "CREATE FUNCTION cdc.[fn_cdc_get_{kind}_changes_{suffix}](@from_lsn binary(10), @to_lsn binary(10), @row_filter_option nvarchar(30)) RETURNS TABLE RETURN SELECT {columns} WHERE 1 = 0"), out)?;
                }
            }
            s.ship(&format!("tables WHERE schema_id = {schema} OR name = 'systranschemas'"))?;
            s.ship(&format!("modules WHERE schema_id = {schema}"))?;
            s.conn.execute_batch("INSERT INTO main.__sys_cdc_state(id, enabled, lsn_seq) VALUES (1, 1, 0) ON CONFLICT(id) DO UPDATE SET enabled = 1")
                .map_err(|e| s.map_sqlite_err(e))
        })?;
        self.instance.set_database_options(&self.current_db(), &[("is_cdc_enabled".into(), "1".into())])
    }

    fn disable_capture(&mut self, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        if !change_capture::is_enabled(&self.conn)? {
            let error = self.capture_disabled();
            outputs.push(ExecOutput::info(error.number, 0, 1, error.message));
            return Ok(());
        }
        self.capture_change(|s| {
            for capture in change_capture::captures(&s.conn, None)? {
                drop_capture(&s.conn, &capture)?;
            }
            let schema = pockettsql_catalog::schema::ensure_schema(&s.conn, "cdc")?;
            for kind in ["all", "net"] {
                for suffix in ["...", " ... "] {
                    pockettsql_catalog::schema::drop_module(&s.conn, "cdc", &format!("fn_cdc_get_{kind}_changes_{suffix}"), "IF", true)?;
                }
            }
            s.invalidate_db_schema();
            s.run_internal("DROP TABLE cdc.captured_columns, cdc.change_tables, cdc.ddl_history, cdc.index_columns, cdc.lsn_time_mapping, dbo.systranschemas; DROP USER cdc", &mut Vec::new())?;
            s.conn.execute_batch(&format!(
                "DELETE FROM main.__sys_shipped; DELETE FROM main.__sys_cdc_jobs; UPDATE main.__sys_cdc_state SET enabled = 0 WHERE id = 1;
                 DELETE FROM main.__sys_schemas WHERE schema_id = {schema} AND NOT EXISTS(SELECT 1 FROM main.__view_sys_objects WHERE schema_id = {schema})"))
                .map_err(|e| s.map_sqlite_err(e))
        })?;
        self.instance.set_database_options(&self.current_db(), &[("is_cdc_enabled".into(), "0".into())])
    }

    fn enable_table_capture(&mut self, args: &Arguments<'_>, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let (schema, name) = (args.name("source_schema")?, args.name("source_name")?);
        let shown = format!("{schema}.{name}");
        let table = if name.starts_with('#') { None } else { find_table(&self.conn, &schema, &name)? }
            .ok_or_else(|| inside(106, missing_table(&shown)))?;
        let instance = args.text("capture_instance").filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("{}_{}", table.schema_name, table.table_name));
        let all = change_capture::captures(&self.conn, None)?;
        if all.iter().any(|capture| capture.instance.same_name(&instance)) {
            return Err(inside(154, SqlError::new(22926, 16, 1, format!(
                "Could not create a capture instance because the capture instance name '{instance}' already exists in the current database. Specify an explicit unique name for the parameter @capture_instance."))));
        }
        if all.iter().filter(|capture| capture.source_id == table.object_id).count() >= 2 {
            return Err(inside(189, SqlError::new(22962, 16, 1, format!(
                "Two capture instances already exist for source table '{shown}'. A table can have at most two capture instances. If the current tracking options are not appropriate, disable change tracking for the obsolete instance by using sys.sp_cdc_disable_table and retry the operation."))));
        }
        let indexes = pockettsql_catalog::schema::load_table_indexes(&self.conn, table.object_id)?;
        let asked = args.text("index_name").filter(|name| !name.is_empty());
        let index = match &asked {
            Some(asked) => Some(indexes.iter().find(|index| index.is_unique && index.name.same_name(asked)).ok_or_else(|| SqlError::new(22928, 16, 1, format!(
                "Index name '{asked}' is not an index for table '{shown}'. Specify a valid index name for the table.")))?),
            None => indexes.iter().find(|index| index.is_primary_key),
        };
        let net = args.number("supports_net_changes")?.map_or(index.is_some(), |wanted| wanted != 0);
        if net && index.is_none() {
            return Err(SqlError::new(22939, 16, 1,
                "The parameter @supports_net_changes is set to 1, but the source table does not have a primary key defined and no alternate unique index has been specified."));
        }
        let unmapped = || SqlError::new(22942, 16, 1, format!(
            "Columns specified in the captured column list could not be mapped to columns in source table '{shown}'. Verify that the columns specified in the parameter @captured_column_list are delimited properly and match columns in the source table."));
        let mut columns: Vec<&pockettsql_catalog::schema::ColumnCatalogMeta> = table.columns.iter().collect();
        if let Some(list) = args.text("captured_column_list") {
            let names = column_names(&list)
                .ok_or_else(|| SqlError::new(15004, 16, 1, "Name cannot be NULL.").followed_by(unmapped()))?;
            if let Some(unknown) = names.iter().find(|name| !table.columns.iter().any(|c| c.name.same_name(name))) {
                return Err(SqlError::new(22930, 16, 1, format!(
                    "Could not locate '{unknown}' as a column of source table '{shown}'. Specify a valid column name.")).followed_by(unmapped()));
            }
            columns.retain(|c| names.iter().any(|name| c.name.same_name(name)));
        }
        let keys: Vec<String> = index.map(|index| index.columns.clone()).unwrap_or_default();
        if keys.iter().any(|key| !columns.iter().any(|c| c.name.same_name(key))) {
            return Err(SqlError::new(22943, 16, 1,
                "Columns used to uniquely identify a row for net change tracking must be included in the list of captured columns. Add either the primary key columns of the source table, or the columns defined for the index specified in the parameter @index_name to the list of captured columns and retry the operation."));
        }
        let index_name = index.map(|index| index.name.clone());
        let role = args.text("role_name").filter(|role| !role.is_empty());
        let filegroup = args.text("filegroup_name").filter(|name| !name.is_empty());
        let switch = args.number("allow_partition_switch")?.unwrap_or(1) != 0;
        self.capture_change(|s| {
            let out = &mut Vec::new();
            let ct = format!("{instance}_CT");
            let mut declared = String::new();
            for column in &columns {
                let ty = if column.sql_type == SqlType::RowVersion { SqlType::Binary(8) } else { column.sql_type.clone() };
                let collation = column.collation_name.as_deref().and_then(pockettsql_types::collation::declared_name)
                    .filter(|_| ty.is_string()).map(|name| format!(" COLLATE {name}")).unwrap_or_default();
                declared += &format!("{} {}{collation} NULL, ", bracket(&column.name), ty.declared_name());
            }
            s.run_internal(&format!(
                "CREATE TABLE cdc.{0}([__$start_lsn] binary(10) NOT NULL, [__$end_lsn] binary(10) NULL, [__$seqval] binary(10) NOT NULL,
                    [__$operation] int NOT NULL, [__$update_mask] varbinary(128) NULL, {declared}[__$command_id] int NULL);
                 CREATE UNIQUE CLUSTERED INDEX {1} ON cdc.{0}([__$start_lsn], [__$command_id], [__$seqval], [__$operation]);",
                bracket(&ct), bracket(&format!("{ct}_clustered_idx"))), out)?;
            if net {
                s.run_internal(&format!("CREATE UNIQUE NONCLUSTERED INDEX {} ON cdc.{}([__$start_lsn], [__$command_id], [__$seqval], [__$operation])",
                    bracket(&format!("{ct}_idx")), bracket(&ct)), out)?;
            }
            s.create_capture_functions(&instance, &columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), net.then_some(&keys))?;
            let created = find_table(&s.conn, "cdc", &ct)?.ok_or_else(|| SqlError::internal("Missing change table."))?;
            s.ship(&format!("tables WHERE object_id = {}", created.object_id))?;
            change_capture::add_capture(&s.conn, &Capture {
                object_id: created.object_id, source_id: table.object_id, instance: instance.clone(), index: index_name.clone(),
                columns: columns.iter().map(|c| CapturedColumn {
                    name: c.name.clone(), source: (!c.is_computed).then_some(c.column_id), large: is_large(&c.sql_type),
                }).collect(),
            })?;
            change_capture::install(&s.conn, &table)?;
            let number = change_capture::next_lsn(&s.conn, 2)?;
            let start = change_capture::encode_lsn(number + 1);
            change_capture::map_time(&s.conn, &start, number)?;
            let mut rows = format!(
                "INSERT cdc.change_tables(object_id, version, source_object_id, capture_instance, start_lsn, supports_net_changes, role_name, index_name, filegroup_name, create_date, partition_switch)
                 VALUES ({}, 0, {}, {}, {}, {}, {}, {}, {}, GETDATE(), {});",
                created.object_id, table.object_id, text(&instance), binary(&start), i32::from(net), optional(role.as_deref()),
                optional(index_name.as_deref()), optional(filegroup.as_deref()), i32::from(switch));
            for (at, column) in columns.iter().enumerate() {
                rows += &format!("INSERT cdc.captured_columns(object_id, column_name, column_id, column_type, column_ordinal, is_computed) VALUES ({}, {}, {}, {}, {}, {});",
                    created.object_id, text(&column.name), column.column_id, text(column.sql_type.sql_server_name()), at + 1, i32::from(column.is_computed));
            }
            for (at, key) in keys.iter().enumerate() {
                let column = columns.iter().find(|c| c.name.same_name(key)).ok_or_else(|| SqlError::internal("Missing key column."))?;
                rows += &format!("INSERT cdc.index_columns VALUES ({}, {}, {}, {});", created.object_id, text(&column.name), at + 1, column.column_id);
            }
            s.run_internal(&rows, out)?;
            s.conn.execute_batch("INSERT OR IGNORE INTO main.__sys_cdc_jobs VALUES ('capture', 500, 10, 1, 5, 0, 0), ('cleanup', 0, 0, 0, 0, 4320, 5000)")
                .map_err(|e| s.map_sqlite_err(e))
        })?;
        if net {
            outputs.push(ExecOutput::info(22969, 0, 1,
                "Update mask evaluation will be disabled in net_changes_function because the CLR configuration option is disabled."));
        }
        Ok(())
    }

    fn create_capture_functions(&mut self, instance: &str, columns: &[&str], net: Option<&Vec<String>>) -> Result<(), SqlError> {
        const PARAMETERS: &str = "(@from_lsn binary(10), @to_lsn binary(10), @row_filter_option nvarchar(30)) RETURNS TABLE RETURN";
        let option = "LOWER(RTRIM(LTRIM(@row_filter_option)))";
        let ct = bracket(&format!("{instance}_CT"));
        let list = |prefix: &str| columns.iter().map(|name| format!(", {prefix}{}", bracket(name))).collect::<String>();
        let none = columns.iter().map(|name| format!(", NULL AS {}", bracket(name))).collect::<String>();
        let check = |net: u8| format!("sys.fn_cdc_check_parameters({}, @from_lsn, @to_lsn, {option}, {net}) = 0", text(instance));
        let out = &mut Vec::new();
        self.run_internal(&format!(
            "CREATE FUNCTION cdc.{}{PARAMETERS}
             SELECT NULL AS [__$start_lsn], NULL AS [__$seqval], NULL AS [__$operation], NULL AS [__$update_mask]{none} WHERE {}
             UNION ALL SELECT t.[__$start_lsn], t.[__$seqval], t.[__$operation], t.[__$update_mask]{} FROM cdc.{ct} t
             WHERE t.[__$start_lsn] >= @from_lsn AND t.[__$start_lsn] <= @to_lsn AND (t.[__$operation] <> 3 OR {option} = N'all update old')",
            bracket(&format!("fn_cdc_get_all_changes_{instance}")), check(0), list("t.")), out)?;
        let Some(keys) = net else { return Ok(()) };
        let keys = keys.iter().map(|key| format!("t.{}", bracket(key))).collect::<Vec<_>>().join(", ");
        self.run_internal(&format!(
            "CREATE FUNCTION cdc.{}{PARAMETERS}
             SELECT NULL AS [__$start_lsn], NULL AS [__$operation], NULL AS [__$update_mask]{none} WHERE {}
             UNION ALL SELECT r.[__$start_lsn], CASE WHEN r.[__$operation] = 1 THEN 1 WHEN {option} = N'all with merge' THEN 5 WHEN r.[__$first] = 2 THEN 2 ELSE 4 END,
                CAST(NULL AS varbinary(128)){} FROM (
                    SELECT t.[__$start_lsn], t.[__$operation]{},
                        ROW_NUMBER() OVER(PARTITION BY {keys} ORDER BY t.[__$start_lsn] DESC, t.[__$seqval] DESC, t.[__$operation] DESC) AS [__$last],
                        FIRST_VALUE(t.[__$operation]) OVER(PARTITION BY {keys} ORDER BY t.[__$start_lsn], t.[__$seqval], t.[__$operation] ROWS UNBOUNDED PRECEDING) AS [__$first]
                    FROM cdc.{ct} t WHERE t.[__$start_lsn] >= @from_lsn AND t.[__$start_lsn] <= @to_lsn) r
             WHERE r.[__$last] = 1 AND NOT (r.[__$operation] = 1 AND r.[__$first] = 2)",
            bracket(&format!("fn_cdc_get_net_changes_{instance}")), check(1), list("r."), list("t.")), out)
    }

    fn disable_table_capture(&mut self, args: &Arguments<'_>) -> Result<(), SqlError> {
        let (schema, name) = (args.name("source_schema")?, args.name("source_name")?);
        let instance = args.name("capture_instance")?;
        let table = find_table(&self.conn, &schema, &name)?.ok_or_else(|| missing_table(&format!("{schema}.{name}")))?;
        let mut captures = change_capture::captures(&self.conn, Some(table.object_id))?;
        if !instance.same_name("all") {
            captures.retain(|capture| capture.instance.same_name(&instance));
            if captures.is_empty() {
                return Err(SqlError::new(22960, 16, 1, format!(
                    "Change data capture instance '{instance}' has not been enabled for the source table '{schema}.{name}'. Use sys.sp_cdc_help_change_data_capture to verify the capture instance name and retry the operation.")));
            }
        }
        self.capture_change(|s| captures.iter().try_for_each(|capture| drop_capture(&s.conn, capture)))
    }

    fn capture_help(&mut self, args: &Arguments<'_>, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let filled = |name| args.text(name).filter(|value| !value.is_empty());
        let condition = match (filled("source_schema"), filled("source_name")) {
            (None, None) => String::new(),
            (Some(schema), Some(name)) => {
                let table = find_table(&self.conn, &schema, &name)?
                    .ok_or_else(|| SqlError::new(22981, 16, 1, "Object does not exist or access is denied."))?;
                format!(" WHERE c.source_object_id = {}", table.object_id)
            }
            _ => return Err(SqlError::new(22972, 16, 1,
                "When calling stored procedure [sys].sp_cdc_help_change_data capture, if either @source_schema or @source_name is non-null and non-empty, the other parameter must also be non-null and non-empty.")),
        };
        self.run_uncounted(&format!("{HELP}{condition} ORDER BY 1, 2, 3"), outputs)
    }

    fn capture_jobs(&mut self, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let database = self.current_db();
        let rows: Vec<String> = self.conn.prepare("SELECT job_type, maxtrans, maxscans, continuous, pollinginterval, retention, threshold FROM main.__sys_cdc_jobs ORDER BY job_type")
            .and_then(|mut stmt| stmt.query_map([], |r| {
                let kind: String = r.get(0)?;
                let half = |salt: u8| std::hash::BuildHasher::hash_one(
                    &std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default(), (salt, &database, &kind));
                let id = uuid::Uuid::from_u64_pair(half(0), half(1));
                let numbers = (1..7).map(|at| r.get::<_, i64>(at)).collect::<Result<Vec<_>, _>>()?;
                Ok(format!("(CAST('{id}' AS uniqueidentifier), {}, {}, {}, {}, CAST({} AS bit), CAST({} AS bigint), CAST({} AS bigint), CAST({} AS bigint))",
                    text(&kind), text(&format!("cdc.{database}_{kind}")), numbers[0], numbers[1], numbers[2], numbers[3], numbers[4], numbers[5]))
            })?.collect()).map_err(|e| self.map_sqlite_err(e))?;
        let source = if rows.is_empty() {
            "(SELECT NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL WHERE 1 = 0)".to_owned()
        } else {
            format!("(VALUES {})", rows.join(", "))
        };
        self.run_uncounted(&format!(
            "SELECT CAST(job_id AS uniqueidentifier) AS job_id, ISNULL(CAST(job_type AS nvarchar(20)), N'') AS job_type, ISNULL(CAST(job_name AS sysname), N'') AS job_name,
                CAST(maxtrans AS int) AS maxtrans, CAST(maxscans AS int) AS maxscans, CAST(continuous AS bit) AS continuous, CAST(pollinginterval AS bigint) AS pollinginterval,
                CAST(retention AS bigint) AS retention, CAST(threshold AS bigint) AS threshold
             FROM {source} AS j(job_id, job_type, job_name, maxtrans, maxscans, continuous, pollinginterval, retention, threshold)"), outputs)
    }

    fn change_capture_job(&mut self, args: &Arguments<'_>, remove: bool) -> Result<(), SqlError> {
        let kind = args.text("job_type").unwrap_or_else(|| "capture".into()).trim().to_lowercase();
        if kind != "capture" && kind != "cleanup" {
            return Err(SqlError::new(22992, 16, 1, format!(
                "The specified @job_type, {kind}, is not supported. The value specified for the parameter @job_type must be N'capture' to indicate a capture job, or N'cleanup' to indicate a cleanup job.")));
        }
        let mut numbers = [None; 6];
        for (slot, name) in numbers.iter_mut().zip(["maxtrans", "maxscans", "continuous", "pollinginterval", "retention", "threshold"]) {
            *slot = args.number(name)?;
        }
        let [maxtrans, maxscans, continuous, polling, retention, threshold] = numbers;
        self.capture_change(|s| {
            let sql = if remove { "DELETE FROM main.__sys_cdc_jobs WHERE job_type = ?1" } else {
                "INSERT INTO main.__sys_cdc_jobs SELECT ?1, COALESCE(?2, iif(?1 = 'capture', 500, 0)), COALESCE(?3, iif(?1 = 'capture', 10, 0)),
                    COALESCE(?4, ?1 = 'capture'), COALESCE(?5, iif(?1 = 'capture', 5, 0)), COALESCE(?6, iif(?1 = 'capture', 0, 4320)), COALESCE(?7, iif(?1 = 'capture', 0, 5000))
                 WHERE 1 ON CONFLICT(job_type) DO UPDATE SET maxtrans = COALESCE(?2, maxtrans), maxscans = COALESCE(?3, maxscans), continuous = COALESCE(?4, continuous),
                    pollinginterval = COALESCE(?5, pollinginterval), retention = COALESCE(?6, retention), threshold = COALESCE(?7, threshold)"
            };
            let result = if remove { s.conn.execute(sql, [&kind]) }
                else { s.conn.execute(sql, params![kind, maxtrans, maxscans, continuous, polling, retention, threshold]) };
            result.map_err(|e| s.map_sqlite_err(e))?;
            s.conn.execute_batch("UPDATE main.__sys_cdc_state SET retention_minutes = COALESCE((SELECT retention FROM main.__sys_cdc_jobs WHERE job_type = 'cleanup'), retention_minutes)")
                .map_err(|e| s.map_sqlite_err(e))
        })
    }

    /// Runs a procedure of change data capture. False if the name is not one of them.
    pub(super) fn run_capture_procedure(&mut self, name: &str, params: &[RpcParam], outputs: &mut Vec<ExecOutput>) -> Result<bool, SqlError> {
        let name = name.rsplit('.').next().unwrap_or(name).to_ascii_lowercase();
        const SOURCE: &[&str] = &["source_schema", "source_name", "capture_instance"];
        const INSTANCE: &[&str] = &["capture_instance", "low_water_mark", "threshold"];
        const JOB: &[&str] = &["job_type", "maxtrans", "maxscans", "continuous", "pollinginterval", "retention", "threshold"];
        const ADDED_JOB: &[&str] = &["job_type", "start_job", "maxtrans", "maxscans", "continuous", "pollinginterval", "retention", "threshold"];
        let (names, required): (&'static [&'static str], usize) = match name.as_str() {
            "sp_cdc_enable_db" => return self.enable_capture(outputs).map(|()| true),
            "sp_cdc_disable_db" => return self.disable_capture(outputs).map(|()| true),
            "sp_cdc_enable_table" => (&["source_schema", "source_name", "capture_instance", "supports_net_changes", "role_name", "index_name",
                "captured_column_list", "filegroup_name", "allow_partition_switch"], 2),
            "sp_cdc_disable_table" => (SOURCE, 3),
            "sp_cdc_help_change_data_capture" => (SOURCE, 0),
            "sp_cdc_get_captured_columns" | "sp_cdc_get_ddl_history" => (INSTANCE, 1),
            "sp_cdc_cleanup_change_table" => (INSTANCE, 2),
            "sp_cdc_change_job" | "sp_cdc_drop_job" => (JOB, 0),
            "sp_cdc_add_job" => (ADDED_JOB, 1),
            "sp_cdc_help_jobs" | "sp_cdc_scan" | "sp_cdc_start_job" | "sp_cdc_stop_job" => (&[], 0),
            _ => return Ok(false),
        };
        let args = Arguments::new(&name, names, required, params)?;
        if name == "sp_cdc_enable_table" && args.find("role_name").is_none() {
            return Err(SqlError::new(201, 16, 4, "Procedure or function 'sp_cdc_enable_table' expects parameter '@role_name', which was not supplied."));
        }
        if !change_capture::is_enabled(&self.conn)? {
            return Err(if name == "sp_cdc_cleanup_change_table" {
                SqlError::new(22910, 16, 1, format!(
                    "The cleanup request for database '{}' failed.  The database is not enabled for Change Data Capture.", self.current_db()))
            } else {
                self.capture_disabled()
            });
        }
        let of_instance = |sql: &str, order: &str| -> Result<String, SqlError> {
            Ok(format!("{sql} WHERE c.capture_instance = {} ORDER BY {order}", optional(args.text("capture_instance").as_deref())))
        };
        match name.as_str() {
            "sp_cdc_enable_table" => self.enable_table_capture(&args, outputs)?,
            "sp_cdc_disable_table" => self.disable_table_capture(&args)?,
            "sp_cdc_help_change_data_capture" => self.capture_help(&args, outputs)?,
            "sp_cdc_get_captured_columns" => self.run_uncounted(&of_instance(COLUMNS, "k.column_ordinal")?, outputs)?,
            "sp_cdc_get_ddl_history" => self.run_internal(&of_instance(HISTORY, "h.ddl_lsn")?, outputs)?,
            "sp_cdc_help_jobs" => self.capture_jobs(outputs)?,
            "sp_cdc_change_job" | "sp_cdc_add_job" => self.change_capture_job(&args, false)?,
            "sp_cdc_drop_job" => self.change_capture_job(&args, true)?,
            "sp_cdc_cleanup_change_table" => {
                let start = match args.value("low_water_mark") {
                    Some(SqlValue::Binary(bytes)) => Some(bytes.to_vec()),
                    _ => None,
                };
                let instance = args.text("capture_instance").unwrap_or_default();
                self.capture_change(|s| change_capture::cleanup_change_table(&s.conn, &instance, start))?;
            }
            _ => {}
        }
        Ok(true)
    }

    /// Tells the triggers how the server changes the rows of the statement.
    pub(super) fn announce_write(&self, table: Option<&TableMeta>, mode: impl FnOnce(&Self, &TableMeta) -> Result<WriteMode, SqlError>) -> Result<(), SqlError> {
        let Some(table) = table.filter(|table| table.object_id > 0 && !table.physical_name.contains('.')) else { return Ok(()) };
        if change_capture::is_captured(&self.conn, table.object_id)? {
            let mode = mode(self, table)?;
            self.runtime.read().capture.writes(table.object_id, mode);
        }
        Ok(())
    }

    /// Moves the changes of the transaction to the change tables.
    pub(super) fn flush_captures(&self) -> Result<(), SqlError> {
        let capture = Arc::clone(&self.runtime.read().capture);
        if capture.take_logged() { change_capture::flush(&self.conn) } else { Ok(()) }
    }

    /// A write that SQLite committed on its own has left its changes in the log.
    pub(super) fn flush_late_captures(&self) -> Result<(), SqlError> {
        let capture = Arc::clone(&self.runtime.read().capture);
        if !capture.take_logged() {
            return Ok(());
        }
        pockettsql_binder::ddl::atomic_ddl(&self.conn, || change_capture::flush(&self.conn))
    }

    /// How an UPDATE of these columns replaces the rows.
    pub(super) fn update_mode(&self, table: &TableMeta, update: &UpdateStmt) -> Result<WriteMode, SqlError> {
        let written = |name: &str| update.assignments.iter().any(|(column, value)| column.same_name(name) && !is_column(value, name));
        self.key_mode(table, &written, |keys, clustered| single_row(update, keys, clustered))
    }

    fn key_mode(&self, table: &TableMeta, written: &dyn Fn(&str) -> bool, single: impl Fn(&[String], bool) -> bool) -> Result<WriteMode, SqlError> {
        let indexes = pockettsql_catalog::schema::load_table_indexes(&self.conn, table.object_id)?;
        let clustered: Option<i64> = self.conn.query_row(
            "SELECT index_id FROM main.__sys_indexes WHERE object_id = ?1 AND COALESCE(is_clustered, is_primary_key) = 1",
            [table.object_id], |r| r.get(0)).optional().map_err(|e| self.map_sqlite_err(e))?;
        let clustered = indexes.iter().find(|index| Some(index.index_id) == clustered);
        let changes = |columns: &[String]| columns.iter().any(|name| written(name));
        let unique: Vec<_> = indexes.iter().filter(|index| index.is_unique).collect();
        let moved = clustered.is_some_and(|index| changes(&index.columns));
        if !moved && !unique.iter().any(|index| changes(&index.columns)) || unique.iter().any(|index| single(&index.columns, clustered.is_some())) {
            return Ok(WriteMode::InPlace);
        }
        Ok(if moved { WriteMode::Sorted } else { WriteMode::Replaced })
    }

    pub(super) fn merge_mode(&self, table: &TableMeta, merge: &pockettsql_parser::MergeStmt) -> Result<WriteMode, SqlError> {
        use pockettsql_parser::{MergeMatchedAction, MergeWhen};
        let events = crate::merge::action_events(merge);
        if [TriggerEvent::Insert, TriggerEvent::Update, TriggerEvent::Delete].iter().all(|event| events.contains(event)) {
            return Ok(WriteMode::Sorted);
        }
        let written = |name: &str| merge.when_clauses.iter().any(|when| match when {
            MergeWhen::Matched { action: MergeMatchedAction::Update(items), .. }
            | MergeWhen::NotMatchedBySource { action: MergeMatchedAction::Update(items), .. } =>
                items.iter().any(|(column, value)| column.same_name(name) && !is_column(value, name)),
            _ => false,
        });
        Ok(match self.key_mode(table, &written, |_, _| false)? {
            WriteMode::InPlace => WriteMode::Merged,
            mode => mode,
        })
    }
}

/// Whether the server stores the values apart from the row.
fn is_large(ty: &SqlType) -> bool {
    matches!(ty, SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None)
        | SqlType::Text | SqlType::NText | SqlType::Image | SqlType::Xml)
}

/// Whether the value is the column itself.
fn is_column(value: &Expr, name: &str) -> bool {
    match value {
        Expr::Ident(found) | Expr::QuotedIdent(found) => found.same_name(name),
        Expr::CompoundIdent(parts) => parts.last().is_some_and(|found| found.same_name(name)),
        _ => false,
    }
}

fn is_constant(value: &Expr) -> bool {
    matches!(value, Expr::Int(_) | Expr::Float(_) | Expr::String { .. } | Expr::Binary(_) | Expr::Money(_) | Expr::Var(_) | Expr::Null)
        || matches!(value, Expr::Unary { expr, .. } if is_constant(expr))
}

/// Whether the statement can only write one row: a condition gives each
/// column of a unique key, or the statement sets all of them to constants.
/// The server uses the second rule only for a table with a clustered index.
fn single_row(update: &UpdateStmt, keys: &[String], clustered: bool) -> bool {
    fn fixes(condition: &Expr, key: &str) -> bool {
        match condition {
            Expr::BinaryOp { op: BinaryOp::And, left, right } => fixes(left, key) || fixes(right, key),
            Expr::BinaryOp { op: BinaryOp::Eq, left, right } =>
                is_column(left, key) && is_constant(right) || is_column(right, key) && is_constant(left),
            Expr::InList { expr, list, negated: false } => is_column(expr, key) && matches!(list.as_slice(), [value] if is_constant(value)),
            Expr::Between { expr, low, high, negated: false } => is_column(expr, key) && is_constant(low) && low == high,
            _ => false,
        }
    }
    let known = update.where_clause.as_ref().is_some_and(|condition| keys.iter().all(|key| fixes(condition, key)));
    known || clustered && keys.iter().all(|key| update.assignments.iter().any(|(column, value)| column.same_name(key) && is_constant(value)))
}

#[cfg(test)]
mod tests {
    use super::column_names;

    #[test]
    fn column_lists_can_have_brackets() {
        assert_eq!(column_names(" a, [b c] ,[d]]e]"), Some(vec!["a".into(), "b c".into(), "d]e".into()]));
        assert_eq!(column_names(""), None);
        assert_eq!(column_names("a,"), None);
        assert_eq!(column_names("[a"), None);
    }
}
