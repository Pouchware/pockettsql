use chrono::Utc;
use pockettsql_types::{SqlError, SqlType};
use rusqlite::{Connection, OptionalExtension, params};


mod crud;
mod rebuild;
pub use rebuild::{TableCopy, rebuild_table, table_clauses};
mod identity;
mod timestamps;
mod typed_keys;
mod rowversion;
pub use rowversion::{advance_rowversion, install_rowversion, remove_rowversion};
pub use identity::{identity_start, identity_state_table, install_identity_state};
mod tables_ddl;
mod views_meta;
mod views_sql;

pub use crud::*;
pub use tables_ddl::{bind_foreign_key_index, initialize_msdb_agent_tables};
pub use views_meta::{resolve_system_view, spt_values};
pub use views_sql::{
    catalog_view_sql_for_conn, ensure_catalog_view, ensure_catalog_views, inline_catalog_view_sql,
};

/// `PRAGMA main.user_version` once catalog tables, migrations, timestamp
/// normalization, measured-order indexes, and slim core views are installed.
/// Must stay strictly greater than `timestamps::MEASURED_ORDER` (2).
pub const CATALOG_SCHEMA_VERSION: i64 = 3;

pub fn catalog_schema_version(conn: &Connection) -> Result<i64, SqlError> {
    conn.query_row("PRAGMA main.user_version", [], |r| r.get(0))
        .map_err(storage_error)
}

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
    pub user_type: Option<i32>,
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

#[derive(Debug, Clone, PartialEq)]
pub struct TableMeta {
    pub object_id: i64,
    pub schema_id: i64,
    pub schema_name: String,
    pub table_name: String,
    pub physical_name: String,
    pub filegroup: String,
    pub columns: Vec<ColumnCatalogMeta>,
    /// The catalog counts the identity values, not SQLite.
    pub counts_identity: bool,
    pub versioning: Versioning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Versioning {
    #[default]
    Off,
    /// The table has a history table.
    Current,
    /// The table keeps the old rows of another table.
    History,
}

impl TableMeta {
    /// The start and end columns of the SYSTEM_TIME period.
    pub fn period(&self) -> Option<(&ColumnCatalogMeta, &ColumnCatalogMeta)> {
        let find = |end| self.columns.iter().find(|c| c.period == Some(end));
        Some((find(PeriodEnd::RowStart)?, find(PeriodEnd::RowEnd)?))
    }

    pub fn full_name(&self, database: &str) -> String {
        format!("{database}.{}.{}", self.schema_name, self.table_name)
    }

    /// A history table accepts no writes. `write` names the operation.
    pub fn accepts(&self, write: HistoryWrite, database: impl FnOnce() -> String) -> Result<(), SqlError> {
        if self.versioning != Versioning::History {
            return Ok(());
        }
        let name = self.full_name(&database());
        let (number, text) = match write {
            HistoryWrite::Insert => (13559, format!("Cannot insert rows in a temporal history table '{name}'.")),
            HistoryWrite::Delete => (13560, format!("Cannot delete rows from a temporal history table '{name}'.")),
            HistoryWrite::Update => (13561, format!("Cannot update rows in a temporal history table '{name}'.")),
            HistoryWrite::Merge => (13562, format!("Cannot perform MERGE operation on temporal history table '{name}'.")),
        };
        Err(SqlError::new(number, 16, 1, text))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryWrite {
    Insert,
    Update,
    Delete,
    Merge,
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

#[derive(Debug, Clone, PartialEq)]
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
    /// The end of the SYSTEM_TIME period that the column holds.
    pub period: Option<PeriodEnd>,
    pub hidden: bool,
    pub rowguid: bool,
    /// The alias type or the CLR type in sys.types.
    pub user_type: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeriodEnd {
    RowStart = 1,
    RowEnd = 2,
}

impl ColumnCatalogMeta {
    /// The code page of the text in this column.
    pub fn code_page(&self) -> u16 {
        self.collation_name.as_deref().and_then(pockettsql_types::CollationInfo::find)
            .map_or(1252, |info| info.code_page)
    }

    fn writable(&self) -> Result<(), SqlError> {
        if self.is_computed {
            return Err(SqlError::new(271, 16, 1, format!(
                "The column \"{}\" cannot be modified because it is either a computed column or is the result of a UNION operator.", self.name)));
        }
        Ok(())
    }

    /// `table` gives the three-part name of the table.
    pub fn validate_insert_value(&self, is_default: bool, table: impl FnOnce() -> String) -> Result<(), SqlError> {
        self.writable()?;
        if self.period.is_some() && !is_default {
            return Err(SqlError::new(13536, 16, 1, format!(
                "Cannot insert an explicit value into a GENERATED ALWAYS column in table '{}'. Use INSERT with a column list to exclude the GENERATED ALWAYS column, or insert a DEFAULT into GENERATED ALWAYS column.",
                table())));
        }
        if self.sql_type == SqlType::RowVersion && !is_default {
            return Err(SqlError::new(273, 16, 1, "Cannot insert an explicit value into a timestamp column. Use INSERT with a column list to exclude the timestamp column, or insert a DEFAULT into the timestamp column."));
        }
        Ok(())
    }

    pub fn validate_update(&self, table: impl FnOnce() -> String) -> Result<(), SqlError> {
        self.writable()?;
        if self.period.is_some() {
            return Err(SqlError::new(13537, 16, 1, format!("Cannot update GENERATED ALWAYS columns in table '{}'.", table())));
        }
        if self.sql_type == SqlType::RowVersion {
            return Err(SqlError::new(272, 16, 1, "Cannot update a timestamp column."));
        }
        if self.is_identity {
            return Err(SqlError::new(8102, 16, 1, format!("Cannot update identity column '{}'.", self.name)));
        }
        Ok(())
    }
}

/// SQL Server pads the name of a local temporary table to 128 characters.
pub fn temp_internal_name(name: &str, object_id: i64) -> String {
    if name.starts_with("##") { name.to_owned() } else { format!("{name:_<116}{:012X}", object_id.unsigned_abs()) }
}

pub fn physical_table_name(schema: &str, table: &str) -> String {
    let schema = schema.to_ascii_lowercase();
    let table = table.to_ascii_lowercase();
    // A dot separates attached databases and "__" separates schema from
    // table in legacy names. Escape ambiguous pairs into a disjoint space
    // with neither delimiter. Existing catalogs keep their stored names.
    if schema.contains('.') || table.contains('.') || schema.contains("__") || schema.ends_with('_') {
        use std::fmt::Write;
        let mut name = String::from("pql");
        for component in [&schema, &table] {
            name.push('$');
            for byte in component.bytes() {
                write!(name, "{byte:02x}").expect("format into String");
            }
        }
        name
    } else {
        format!("{schema}__{table}")
    }
}


pub fn initialize_db_catalog(conn: &Connection) -> Result<(), SqlError> {
    let cur_ver = catalog_schema_version(conn)?;
    if cur_ver >= CATALOG_SCHEMA_VERSION {
        if typed_keys::has_candidate_tables(conn)? {
            catalog_transaction(conn, typed_keys::upgrade)?;
        }
        reconcile_text_collations(conn)?;
        return Ok(());
    }
    catalog_transaction(conn, |conn| {
        let ver = catalog_schema_version(conn)?;
        if ver >= CATALOG_SCHEMA_VERSION {
            return Ok(());
        }
        timestamps::rebuild_indexes(conn)?;
        tables_ddl::create_catalog_tables(conn)?;
        typed_keys::upgrade(conn)?;
        reconcile_text_collations(conn)?;
        identity::upgrade(conn)?;
        rowversion::upgrade(conn)?;
        timestamps::upgrade(conn)?;
        crate::change_tracking::upgrade(conn)?;
        crate::change_capture::upgrade(conn)?;
        views_sql::create_core_catalog_views(conn, ver > 0)?;
        tables_ddl::seed_sys_types(conn)?;
        tables_ddl::seed_time_zones(conn)?;
        tables_ddl::seed_principals(conn)?;
        conn.execute_batch(&format!("PRAGMA main.user_version = {CATALOG_SCHEMA_VERSION};"))
            .map_err(storage_error)?;
        Ok(())
    })
}

// Older ALTER COLUMN implementations changed the physical declaration but
// left the previous comparison in __sys_columns. Recover only explicit
// PocketTSQL text declarations, never SQLite's implicit BINARY fallback.
fn reconcile_text_collations(conn: &Connection) -> Result<(), SqlError> {
    let storage = |e: rusqlite::Error| SqlError::internal(e.to_string());
    let mut stmt = conn.prepare(
        "SELECT t.physical_name,c.name,c.object_id,c.column_id,c.collation_name
         FROM __sys_tables t JOIN __sys_columns c ON c.object_id=t.object_id
         JOIN main.sqlite_master m ON m.type='table' AND m.name=t.physical_name
         WHERE t.is_user_table=1 AND c.is_computed=0 AND c.encryption_type IS NULL
           AND c.system_type_id IN (167,175,231,239)"
    ).map_err(storage)?;
    let mut repairs = Vec::new();
    let mut rows = stmt.query([]).map_err(storage)?;
    while let Some(row) = rows.next().map_err(storage)? {
        let table: String = row.get(0).map_err(storage)?;
        let column: String = row.get(1).map_err(storage)?;
        let (_, physical, ..) = conn.column_metadata(Some("main"), &table, &column).map_err(storage)?;
        let Some(physical) = physical else { continue };
        let name = physical.to_str().map_err(|e| SqlError::internal(e.to_string()))?;
        if name.eq_ignore_ascii_case("BINARY") { continue; }
        let canonical = pockettsql_types::collation::declared_name(name)
            .ok_or_else(|| SqlError::internal(format!("Unknown storage collation on {table}.{column}")))?;
        let saved: Option<String> = row.get(4).map_err(storage)?;
        if saved.as_deref() != Some(canonical) {
            repairs.push((canonical, row.get::<_, i64>(2).map_err(storage)?, row.get::<_, i64>(3).map_err(storage)?));
        }
    }
    if repairs.is_empty() {
        return Ok(());
    }
    let apply = |c: &Connection| -> Result<(), SqlError> {
        for &(canonical, oid, cid) in &repairs {
            c.execute(
                "UPDATE __sys_columns SET collation_name=?1 WHERE object_id=?2 AND column_id=?3",
                (canonical, oid, cid),
            )
            .map_err(storage)?;
        }
        Ok(())
    };
    if conn.is_autocommit() {
        catalog_transaction(conn, apply)?;
    } else {
        apply(conn)?;
    }
    Ok(())
}

/// Shared-cache memory databases report a table lock at once. The busy
/// timeout only covers locks between separate files or caches.
pub(crate) fn storage_error(e: rusqlite::Error) -> SqlError {
    storage_error_in("", e)
}

fn storage_error_in(context: &str, e: rusqlite::Error) -> SqlError {
    match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseLocked | rusqlite::ErrorCode::DatabaseBusy) => {
            SqlError::storage_lock()
        }
        _ => SqlError::internal(format!("{context}{e}")),
    }
}

const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 200 } else { 15_000 });

/// Repeat a catalog step rejected by another connection's lock. The step
/// must leave no effect when it fails.
pub fn retry_locked<T>(mut step: impl FnMut() -> Result<T, SqlError>) -> Result<T, SqlError> {
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    let mut delay = std::time::Duration::from_millis(1);
    loop {
        match step() {
            Err(e) if e.origin == pockettsql_types::error::ErrorOrigin::StorageLock && std::time::Instant::now() < deadline => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(std::time::Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

pub(crate) fn catalog_transaction(
    conn: &Connection,
    mut initialize: impl FnMut(&Connection) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    retry_locked(|| catalog_transaction_once(conn, &mut initialize))
}

fn catalog_transaction_once(
    conn: &Connection,
    initialize: &mut dyn FnMut(&Connection) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    // Keep a rollback guard alive through COMMIT. Deferred constraints or
    // lock contention can reject COMMIT while leaving the transaction open.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| storage_error_in("Failed to begin catalog transaction: ", e))?;
    let result = initialize(&tx).and_then(|()| {
        tx.execute_batch("COMMIT;")
            .map_err(|e| storage_error_in("Failed to commit catalog transaction: ", e))
    });
    if let Err(cause) = result {
        if !tx.is_autocommit() {
            tx.rollback().map_err(|e| {
                SqlError::internal(format!("{} Catalog rollback also failed: {e}", cause.message))
            })?;
        }
        return Err(cause);
    }
    Ok(())
}

#[test]
fn catalog_commit_failure_restores_connection_and_schema() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;
        CREATE TABLE parent(id INTEGER PRIMARY KEY);
        CREATE TABLE child(pid INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);").unwrap();
    let error = catalog_transaction(&db, |conn| {
        conn.execute_batch("CREATE TABLE staging(id INTEGER); INSERT INTO child VALUES(7);").unwrap();
        Ok(())
    }).unwrap_err();
    assert!(error.message.contains("Failed to commit catalog transaction"));
    assert!(db.is_autocommit());
    catalog_transaction(&db, |conn| {
        conn.execute_batch("CREATE TABLE staging(id INTEGER);").unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM child", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);
        Ok(())
    }).unwrap();
}

/// A declared column can hide any of SQLite's three names for its storage
/// key. Never substitute a user's (possibly nonunique) column for that key.
pub fn storage_rowid<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<&'static str, SqlError> {
    let aliases = ["rowid", "_rowid_", "oid"];
    let mut hidden = [false; 3];
    for name in names {
        for (slot, alias) in hidden.iter_mut().zip(aliases) {
            *slot |= name.eq_ignore_ascii_case(alias);
        }
    }
    aliases.into_iter().zip(hidden).find_map(|(alias, used)| (!used).then_some(alias))
        .ok_or_else(|| SqlError::internal("All physical row identifier aliases are shadowed."))
}

impl TableMeta {
    pub fn storage_rowid(&self) -> Result<&'static str, SqlError> {
        storage_rowid(self.columns.iter().map(|c| c.name.as_str()))
    }
}
