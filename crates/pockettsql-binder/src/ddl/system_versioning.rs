//! SYSTEM_TIME periods and history tables.
//!
//! The column catalog records the period. Triggers on the table keep the
//! start of the period and copy the old rows to the history table.
use pockettsql_types::collation::Name;
use super::*;
use pockettsql_catalog::schema::{PeriodEnd, Versioning};

const LAST_MOMENT: &str = "9999-12-31 23:59:59.9999999";

fn storage(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

fn scale(ty: &SqlType) -> u8 {
    if let SqlType::DateTime2(scale) = ty { *scale } else { 7 }
}

/// The value that a new row gets in a period column.
pub fn period_default(end: PeriodEnd, ty: &SqlType) -> String {
    let scale = scale(ty);
    match end {
        PeriodEnd::RowStart => format!("tsql_period_start({scale})"),
        PeriodEnd::RowEnd => {
            // The storage always keeps the declared number of digits.
            let digits = if scale == 0 { 19 } else { 20 + usize::from(scale) };
            format!("'{}'", &LAST_MOMENT[..digits])
        }
    }
}

pub(super) fn declared_end(col: &ColumnDef) -> Option<PeriodEnd> {
    match (col.is_row_start, col.is_row_end) {
        (true, _) => Some(PeriodEnd::RowStart),
        (_, true) => Some(PeriodEnd::RowEnd),
        _ => None,
    }
}

fn check_type(name: &str, ty: &SqlType, state: u8) -> Result<(), SqlError> {
    if matches!(ty, SqlType::DateTime2(_)) {
        return Ok(());
    }
    Err(SqlError::new(13501, 16, state, format!("Temporal generated always column '{name}' has invalid data type.")))
}

fn check_precision(start: &SqlType, end: &SqlType) -> Result<(), SqlError> {
    if scale(start) == scale(end) {
        return Ok(());
    }
    Err(SqlError::new(13513, 16, 1, "SYSTEM_TIME period columns cannot have different datatype precision."))
}

fn nullable_period(name: &str, state: u8) -> SqlError {
    SqlError::new(13587, 16, state, format!("Period column '{name}' in a system-versioned temporal table cannot be nullable."))
}

pub(super) fn period_missing() -> SqlError {
    SqlError::new(13509, 16, 1, "Cannot create generated always column when SYSTEM_TIME period is not defined.")
}

fn no_period(state: u8) -> SqlError {
    SqlError::new(13510, 16, state,
        "Cannot set SYSTEM_VERSIONING to ON when SYSTEM_TIME period is not defined and the LEDGER=ON option is not specified.")
}

fn failed(number: i32, state: u8, reason: String) -> SqlError {
    SqlError::new(number, 16, state, format!("Setting SYSTEM_VERSIONING to ON failed because {reason}"))
}

fn full_name(database: &str, meta: &TableMeta) -> String {
    meta.full_name(if database.is_empty() { "master" } else { database })
}

/// The rules for the period in CREATE TABLE.
pub(super) fn check_definition(stmt: &CreateTableStmt, database: &str) -> Result<(), SqlError> {
    let declared = |end| stmt.columns.iter().find(|c| declared_end(c) == Some(end));
    let Some((start, end)) = &stmt.period_system_time else {
        if stmt.columns.iter().any(|c| declared_end(c).is_some()) {
            return Err(period_missing());
        }
        return if stmt.system_versioning { Err(no_period(2)) } else { Ok(()) };
    };
    let column = |name: &str, which, number, text| declared(which)
        .filter(|c| c.name.same_name(name))
        .ok_or_else(|| SqlError::new(number, 16, 1, format!("Temporal 'GENERATED ALWAYS AS ROW {text}' column definition missing.")));
    let start = column(start, PeriodEnd::RowStart, 13504, "START")?;
    let end = column(end, PeriodEnd::RowEnd, 13505, "END")?;
    for col in [start, end] {
        if col.nullable == Some(true) {
            return Err(nullable_period(&col.name, 1));
        }
        check_type(&col.name, &col.sql_type, 1)?;
    }
    check_precision(&start.sql_type, &end.sql_type)?;
    if stmt.system_versioning {
        let key = stmt.columns.iter().any(|c| c.is_primary_key)
            || stmt.constraints.iter().any(|c| matches!(c, TableConstraint::PrimaryKey { .. }));
        if !key {
            let schema = stmt.name.schema_name().unwrap_or("dbo");
            return Err(no_primary_key(&format!("{database}.{schema}.{}", stmt.name.table_name())));
        }
    }
    Ok(())
}

fn no_primary_key(table: &str) -> SqlError {
    SqlError::new(13553, 16, 1, format!("System versioned temporal table '{table}' must have primary key defined."))
}

fn mark(conn: &Connection, meta: &TableMeta, column: &str, end: Option<PeriodEnd>) -> Result<(), SqlError> {
    conn.execute(
        "UPDATE __sys_columns SET generated_always_type=?3, is_hidden=is_hidden AND ?3<>0
         WHERE object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![meta.object_id, column, end.map_or(0, |e| e as i64)]).map(drop).map_err(storage)
}

/// Writes that do not name a period column use the default of the storage.
fn set_storage_defaults(conn: &Connection, meta: &TableMeta, defaults: &[(&str, Option<String>)]) -> Result<(), SqlError> {
    let mut clauses = pockettsql_catalog::schema::table_clauses(conn, &meta.physical_name)?;
    for (column, default) in defaults {
        let current: Option<String> = conn.query_row(
            "SELECT dflt_value FROM pragma_table_xinfo(?1) WHERE name=?2 COLLATE NOCASE",
            params![meta.physical_name, column], |r| r.get(0)).map_err(storage)?;
        let field = sqlite_ident(column).to_ascii_lowercase();
        let clause = clauses.iter_mut().find(|c| c.trim_start().to_ascii_lowercase().starts_with(&field))
            .ok_or_else(|| SqlError::internal("Missing physical period column."))?;
        if let Some(sql) = current {
            let suffix = [format!(" DEFAULT ({sql})"), format!(" DEFAULT {sql}")];
            let rest = suffix.iter().find_map(|s| clause.strip_suffix(s.as_str())).map(str::to_owned);
            *clause = rest.ok_or_else(|| SqlError::internal("Cannot safely replace this physical default."))?;
        }
        if let Some(sql) = default {
            clause.push_str(&format!(" DEFAULT ({sql})"));
        }
    }
    pockettsql_catalog::schema::rebuild_table(conn, &meta.physical_name, &clauses, None)
}

pub(super) fn add_period(conn: &Connection, database: &str, meta: &TableMeta, start: &str, end: &str) -> Result<(), SqlError> {
    let table = full_name(database, meta);
    if meta.period().is_some() {
        return Err(SqlError::new(13597, 16, 2, format!("Temporal SYSTEM_TIME period is already defined on table '{table}'.")));
    }
    let find = |name: &str| meta.columns.iter().find(|c| c.name.same_name(name)).ok_or_else(|| SqlError::new(
        4924, 16, 5, format!("ADD PERIOD FOR SYSTEM_TIME failed because column '{name}' does not exist in table '{}'.", meta.table_name)));
    let (start, end) = (find(start)?, find(end)?);
    for col in [start, end] {
        check_type(&col.name, &col.sql_type, 3)?;
        if col.nullable {
            return Err(nullable_period(&col.name, 3));
        }
    }
    check_precision(&start.sql_type, &end.sql_type)?;
    let last = period_default(PeriodEnd::RowEnd, &end.sql_type);
    let exists = |filter: &str| conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {} WHERE {filter})", sqlite_table_ref(&meta.physical_name)), [], |r| r.get::<_, bool>(0))
        .map_err(storage);
    if exists(&format!("{}<>{last}", sqlite_ident(&end.name)))? {
        return Err(SqlError::new(13575, 16, 0, format!(
            "ADD PERIOD FOR SYSTEM_TIME failed because table '{table}' contains records where end of period is not equal to MAX datetime.")));
    }
    let now = period_default(PeriodEnd::RowStart, &start.sql_type);
    if exists(&format!("{}>{now}", sqlite_ident(&start.name)))? {
        return Err(SqlError::new(13542, 16, 0, format!(
            "ADD PERIOD FOR SYSTEM_TIME on table '{table}' failed because there are open records with start of period set to a value in the future.")));
    }
    set_storage_defaults(conn, meta, &[(&start.name, Some(now)), (&end.name, Some(last))])?;
    mark(conn, meta, &start.name, Some(PeriodEnd::RowStart))?;
    mark(conn, meta, &end.name, Some(PeriodEnd::RowEnd))
}

pub(super) fn drop_period(conn: &Connection, database: &str, meta: &TableMeta) -> Result<(), SqlError> {
    let table = full_name(database, meta);
    let Some((start, end)) = meta.period() else {
        return Err(SqlError::new(13593, 16, 1, format!(
            "SYSTEM_TIME period cannot be dropped from table '{table}', because SYSTEM_TIME period does not exist.")));
    };
    if meta.versioning == Versioning::Current {
        return Err(SqlError::new(13592, 16, 1, format!(
            "Cannot drop SYSTEM_TIME period from table '{table}' when SYSTEM_VERSIONING is ON.")));
    }
    set_storage_defaults(conn, meta, &[(&start.name, None), (&end.name, None)])?;
    mark(conn, meta, &start.name, None)?;
    mark(conn, meta, &end.name, None)
}

pub(super) fn set_hidden(conn: &Connection, meta: &TableMeta, column: &ColumnCatalogMeta, hidden: bool) -> Result<(), SqlError> {
    if column.period.is_none() {
        return Err(SqlError::new(13735, 16, 1, format!(
            "Cannot alter HIDDEN attribute on column '{}' in table '{}' because this column is not a generated always column.",
            column.name, meta.table_name)));
    }
    conn.execute("UPDATE __sys_columns SET is_hidden=?3 WHERE object_id=?1 AND column_id=?2",
        params![meta.object_id, column.column_id, hidden]).map(drop).map_err(storage)
}

pub(super) fn stop(conn: &Connection, database: &str, meta: &TableMeta) -> Result<(), SqlError> {
    if meta.versioning != Versioning::Current {
        return Err(SqlError::new(13591, 16, 1, format!(
            "SYSTEM_VERSIONING is not turned ON for table '{}'.", full_name(database, meta))));
    }
    conn.execute("DELETE FROM __sys_temporal_tables WHERE object_id=?1", [meta.object_id]).map(drop).map_err(storage)
}

pub(super) fn start(
    conn: &Connection, database: &str, meta: &TableMeta, history: Option<&ObjectName>, consistency_check: bool,
) -> Result<(), SqlError> {
    let table = full_name(database, meta);
    if meta.versioning == Versioning::Current {
        return Err(SqlError::new(13596, 16, 1, format!("SYSTEM_VERSIONING is already turned ON for table '{table}'.")));
    }
    let Some((start, end)) = meta.period() else { return Err(no_period(1)) };
    if !meta.columns.iter().any(|c| c.is_primary_key) {
        return Err(no_primary_key(&table));
    }
    let name = match history {
        Some(name) => name.clone(),
        None => unused_history_name(conn, meta)?,
    };
    let Some(schema) = name.schema_name() else {
        return Err(SqlError::new(13539, 15, 1, format!(
            "Setting SYSTEM_VERSIONING to ON failed because history table '{}' is not specified in two-part name format.", name.display())));
    };
    let find = || find_table(conn, schema, name.table_name());
    let history = match find()? {
        Some(existing) => {
            check_history(conn, database, meta, &existing, consistency_check)?;
            existing
        }
        None => {
            create_history(conn, meta, &name, &start.name, &end.name)?;
            find()?.ok_or_else(|| SqlError::invalid_object(&name.display()))?
        }
    };
    upsert_temporal_meta(conn, meta.object_id, &start.name, &end.name, history.object_id, &history.physical_name, true)
}

fn unused_history_name(conn: &Connection, meta: &TableMeta) -> Result<ObjectName, SqlError> {
    let base = format!("MSSQL_TemporalHistoryFor_{}", meta.object_id);
    let mut table = base.clone();
    let mut next = 0u32;
    while find_table(conn, &meta.schema_name, &table)?.is_some() {
        next += 1;
        table = format!("{base}_{next:08X}");
    }
    Ok(ObjectName { parts: vec![meta.schema_name.clone(), table] })
}

/// A stored type without the properties that a history table does not have.
fn history_type(ty: &SqlType) -> SqlType {
    if *ty == SqlType::RowVersion { SqlType::Binary(8) } else { ty.clone() }
}

fn history_column(col: &ColumnCatalogMeta) -> ColumnDef {
    ColumnDef {
        nullable: Some(col.nullable),
        collation: col.collation_name.clone(),
        ..ColumnDef::new(col.name.clone(), history_type(&col.sql_type))
    }
}

fn create_history(conn: &Connection, meta: &TableMeta, name: &ObjectName, start: &str, end: &str) -> Result<(), SqlError> {
    let stmt = CreateTableStmt {
        text_place: false,
        name: name.clone(),
        columns: meta.columns.iter().map(history_column).collect(),
        constraints: Vec::new(),
        period_system_time: None,
        system_versioning: false,
        history_table: None,
        filegroup: None,
        partitioned_on: None,
    };
    create_table_inner(conn, &stmt, &[], "")?;
    let key = |name: &str| OrderByExpr { expr: Expr::Ident(name.to_owned()), asc: true };
    let index = CreateIndexStmt {
        data_space: None,
        clustered: true,
        name: format!("ix_{}", name.table_name()),
        table: name.clone(),
        unique: false,
        columns: vec![key(end), key(start)],
        included_columns: Vec::new(),
        where_clause: None,
        ignore_dup_key: false,
        kind: IndexKind::Rows,
        drop_existing: false,
    };
    let created = find_table(conn, name.schema_name().unwrap_or("dbo"), name.table_name())?
        .ok_or_else(|| SqlError::invalid_object(&name.display()))?;
    execute_create_index_on_meta(conn, &created, &index, true)
}

fn check_history(
    conn: &Connection, database: &str, meta: &TableMeta, history: &TableMeta, consistency_check: bool,
) -> Result<(), SqlError> {
    let (table, other) = (full_name(database, meta), full_name(database, history));
    if history.versioning != Versioning::Off {
        return Err(SqlError::new(13514, 16, 1, format!("History table '{other}' is already in use.")));
    }
    if history.columns.len() != meta.columns.len() {
        return Err(failed(13523, 1, format!(
            "table '{table}' has {} columns and table '{other}' has {} columns.", meta.columns.len(), history.columns.len())));
    }
    for (i, (own, past)) in meta.columns.iter().zip(&history.columns).enumerate() {
        if !own.name.same_name(&past.name) {
            return Err(failed(13524, 1, format!(
                "column '{}' at ordinal {} in history table '{other}' has a different name than the column '{}' at the same ordinal in table '{table}'.",
                past.name, i + 1, own.name)));
        }
        if history_type(&own.sql_type) != history_type(&past.sql_type) {
            return Err(failed(13525, 1, format!(
                "column '{}' has data type {} in history table '{other}' which is different from corresponding column type {} in table '{table}'.",
                own.name, past.sql_type.sql_server_name(), own.sql_type.sql_server_name())));
        }
        if own.nullable != past.nullable {
            return Err(failed(13531, 1, format!(
                "column '{}' does not have the same nullability attribute in tables '{table}' and '{other}'.", own.name)));
        }
    }
    let unique: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id=?1 AND is_unique=1)", [history.object_id], |r| r.get(0)).map_err(storage)?;
    if unique {
        return Err(failed(13515, 1, format!(
            "history table '{other}' has custom unique keys defined. Consider dropping all unique keys and trying again.")));
    }
    if !consistency_check {
        return Ok(());
    }
    let (start, end) = meta.period().ok_or_else(|| no_period(1))?;
    let (s, e) = (sqlite_ident(&start.name), sqlite_ident(&end.name));
    let from = sqlite_table_ref(&history.physical_name);
    let exists = |sql: String| conn.query_row(&format!("SELECT EXISTS({sql})"), [], |r| r.get::<_, bool>(0)).map_err(storage);
    if exists(format!("SELECT 1 FROM {from} WHERE {e}<{s}"))? {
        return Err(failed(13541, 0, format!(
            "history table '{other}' contains invalid records with end of period set before start.")));
    }
    if exists(format!("SELECT 1 FROM {from} WHERE {e}>{}", period_default(PeriodEnd::RowStart, &end.sql_type)))? {
        return Err(failed(13543, 0, format!(
            "history table '{other}' contains invalid records with end of period set to a value in the future.")));
    }
    // Between two ordered versions of a key the later one starts first only
    // if they overlap.
    let keys = meta.columns.iter().filter(|c| c.is_primary_key).map(|c| sqlite_ident(&c.name)).collect::<Vec<_>>().join(", ");
    if exists(format!(
        "SELECT 1 FROM (SELECT {s} AS s, LAG({e}) OVER (PARTITION BY {keys} ORDER BY {s}, {e}) AS before FROM {from} WHERE {s}<{e}) WHERE s<before"))?
    {
        return Err(failed(13573, 0, format!("history table '{other}' contains overlapping records.")));
    }
    Ok(())
}

/// The period triggers of a table. SQLite does not change a column that a
/// trigger reads.
pub(super) fn remove_triggers(conn: &Connection, meta: &TableMeta) -> Result<(), SqlError> {
    let (schema, bare) = meta.physical_name.split_once('.').unwrap_or(("main", &meta.physical_name));
    let schema = sqlite_ident(schema);
    let names = conn.prepare(&format!(
        "SELECT name FROM {schema}.sqlite_master WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE AND name GLOB '__temporal_a[ud]_*'"))
        .and_then(|mut s| s.query_map([bare], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()).map_err(storage)?;
    for name in names {
        conn.execute_batch(&format!("DROP TRIGGER {schema}.{}", sqlite_ident(&name))).map_err(storage)?;
    }
    Ok(())
}

pub(super) fn install_triggers(conn: &Connection, meta: &TableMeta) -> Result<(), SqlError> {
    remove_triggers(conn, meta)?;
    let Some((start, end)) = meta.period() else { return Ok(()) };
    let (schema, table) = match meta.physical_name.split_once('.') {
        Some((schema, bare)) => (format!("{}.", sqlite_ident(schema)), sqlite_ident(bare)),
        None => (String::new(), sqlite_ident(&meta.physical_name)),
    };
    let key = meta.storage_rowid()?;
    let id = meta.object_id;
    let now = |col: &ColumnCatalogMeta| period_default(PeriodEnd::RowStart, &col.sql_type);
    let archive = match pockettsql_catalog::find_temporal_meta(conn, id)?.filter(|t| t.enabled) {
        None => None,
        Some(link) => {
            let stored = pockettsql_catalog::load_columns(conn, link.history_object_id)?;
            // Databases of earlier versions do not keep computed columns.
            let columns: Vec<_> = meta.columns.iter()
                .filter(|c| stored.iter().any(|s| s.name.same_name(&c.name))).collect();
            let names = columns.iter().map(|c| sqlite_ident(&c.name)).collect::<Vec<_>>().join(", ");
            let values = columns.iter().map(|c| if c.period == Some(PeriodEnd::RowEnd) {
                now(end)
            } else {
                format!("OLD.{}", sqlite_ident(&c.name))
            }).collect::<Vec<_>>().join(", ");
            Some(format!("INSERT INTO {} ({names}) VALUES ({values});", sqlite_ident(&link.history_physical_name)))
        }
    };
    let copy = archive.as_deref().unwrap_or_default();
    let field = sqlite_ident(&start.name);
    // The trigger that stamps a rowversion column updates the row again.
    let written = meta.columns.iter().filter(|c| c.period.is_none() && !c.is_computed && c.sql_type != SqlType::RowVersion)
        .map(|c| sqlite_ident(&c.name)).collect::<Vec<_>>().join(", ");
    conn.execute_batch(&format!(
        "CREATE TRIGGER {schema}{} AFTER UPDATE OF {written} ON {table} BEGIN
            {copy}
            UPDATE {table} SET {field} = {} WHERE {key} = NEW.{key};
        END;",
        sqlite_ident(&format!("__temporal_au_{id}")), now(start))).map_err(storage)?;
    if archive.is_some() {
        conn.execute_batch(&format!(
            "CREATE TRIGGER {schema}{} AFTER DELETE ON {table} BEGIN {copy} END;",
            sqlite_ident(&format!("__temporal_ad_{id}")))).map_err(storage)?;
    }
    Ok(())
}

/// Refuses an action that the versioning of the table does not allow.
pub(super) fn check_action(conn: &Connection, database: &str, meta: &TableMeta, action: &AlterTableAction) -> Result<(), SqlError> {
    let table = full_name(database, meta);
    let column = |name: &str| meta.columns.iter().find(|c| c.name.same_name(name));
    if meta.versioning == Versioning::History {
        return Err(match action {
            AlterTableAction::AddColumn(_) => refused(13550, "Add column", &table),
            AlterTableAction::DropColumn { .. } => refused(13551, "Drop column", &table),
            AlterTableAction::AlterColumn(col) => SqlError::new(13548, 16, 1, format!(
                "Cannot alter column '{}' on table '{table}' because it is not a supported operation on system-versioned temporal or ledger tables.", col.name)),
            _ => return Ok(()),
        });
    }
    let current = meta.versioning == Versioning::Current;
    match action {
        AlterTableAction::AlterColumn(col) if column(&col.name).is_some_and(|c| c.period.is_some()) => Err(SqlError::new(13599, 16, 1,
            format!("Period column '{}' in a system-versioned temporal table cannot be altered.", col.name))),
        AlterTableAction::DropColumn { name, .. } if let Some(col) = column(name).filter(|c| c.period.is_some()) => {
            if !current {
                return Err(SqlError::new(13588, 16, 1, format!(
                    "Column '{}' in table '{table}' cannot be dropped because it is a part of period definition.", col.name)));
            }
            let history = history_of(conn, meta)?;
            Err(SqlError::new(5074, 16, 1, format!("The index 'ix_{}' is dependent on column '{}'.", history.table_name, col.name))
                .followed_by(SqlError::new(4922, 16, 9, format!(
                    "ALTER TABLE DROP COLUMN {} failed because one or more objects access this column.", col.name))))
        }
        AlterTableAction::AddColumn(col) if current && col.computed_expr.is_some() => Err(SqlError::new(13724, 16, 1,
            "System-versioned table schema modification failed because adding computed column while system-versioning is ON is not supported.")),
        AlterTableAction::AddColumn(col) if current && col.identity.is_some() => Err(SqlError::new(13704, 16, 1, format!(
            "System-versioned table schema modification failed because history table '{}' has IDENTITY column specification. Consider dropping all IDENTITY column specifications and trying again.",
            full_name(database, &history_of(conn, meta)?)))),
        _ => Ok(()),
    }
}

/// The error of an operation that a versioned table does not support.
pub fn refused(number: i32, operation: &str, table: &str) -> SqlError {
    SqlError::new(number, 16, 1, format!(
        "{operation} operation failed on table '{table}' because it is not a supported operation on system-versioned temporal tables."))
}

pub(super) fn history_of(conn: &Connection, meta: &TableMeta) -> Result<TableMeta, SqlError> {
    let missing = || SqlError::internal("The history table is missing.");
    let link = pockettsql_catalog::find_temporal_meta(conn, meta.object_id)?.ok_or_else(missing)?;
    let (schema, table): (String, String) = conn.query_row(
        "SELECT s.name, t.name FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id=t.schema_id WHERE t.object_id=?1",
        [link.history_object_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(storage)?;
    find_table(conn, &schema, &table)?.ok_or_else(missing)
}

/// The same change for the history table. `changed` is the table after it.
pub(super) fn mirrored(action: &AlterTableAction, changed: &TableMeta) -> Option<AlterTableAction> {
    Some(match action {
        AlterTableAction::AddColumn(col) => {
            let stored = changed.columns.iter().find(|c| c.name.same_name(&col.name))?;
            AlterTableAction::AddColumn(ColumnDef {
                default: col.default.clone(),
                default_metadata: col.default_metadata.as_ref().map(|d| Box::new(pockettsql_parser::DefaultMetadata { name: None, ..(**d).clone() })),
                ..history_column(stored)
            })
        }
        AlterTableAction::AlterColumn(_) | AlterTableAction::DropColumn { .. } => action.clone(),
        _ => return None,
    })
}
