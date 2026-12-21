use chrono::Utc;
use pockettsql_types::{SqlError, SqlType};
use rusqlite::{Connection, OptionalExtension, params};


mod crud;
mod rebuild;
pub use rebuild::{TableCopy, rebuild_table, table_clauses};
mod identity;
mod offset_keys;
mod rowversion;
pub use rowversion::{advance_rowversion, install_rowversion, remove_rowversion};
pub use identity::{identity_state_table, install_identity_state};
mod tables_ddl;
mod views_meta;
mod views_sql;

pub use crud::*;
pub use tables_ddl::{bind_foreign_key_index, initialize_msdb_agent_tables};
pub use views_meta::resolve_system_view;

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

#[derive(Debug, Clone, PartialEq)]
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
}

impl ColumnCatalogMeta {
    fn writable(&self) -> Result<(), SqlError> {
        if self.is_computed {
            return Err(SqlError::new(271, 16, 1, format!("Cannot modify computed column '{}'.", self.name)));
        }
        Ok(())
    }

    pub fn validate_insert_value(&self, is_default: bool) -> Result<(), SqlError> {
        self.writable()?;
        if self.sql_type == SqlType::RowVersion && !is_default {
            return Err(SqlError::new(273, 16, 1, "Cannot insert an explicit value into a timestamp column."));
        }
        Ok(())
    }

    pub fn validate_update(&self) -> Result<(), SqlError> {
        self.writable()?;
        if self.sql_type == SqlType::RowVersion {
            return Err(SqlError::new(272, 16, 1, "Cannot update a timestamp column."));
        }
        if self.is_identity {
            return Err(SqlError::new(8102, 16, 1, format!("Cannot update identity column '{}'.", self.name)));
        }
        Ok(())
    }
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
    catalog_transaction(conn, |conn| {
        tables_ddl::create_catalog_tables(conn)?;
        offset_keys::upgrade(conn)?;
        identity::upgrade(conn)?;
        rowversion::upgrade(conn)?;
        views_sql::create_catalog_views(conn)?;
        tables_ddl::seed_sys_types(conn)?;
        tables_ddl::seed_time_zones(conn)?;
        tables_ddl::seed_principals(conn)?;
        Ok(())
    })
}

pub(crate) fn catalog_transaction(
    conn: &Connection,
    initialize: impl FnOnce(&Connection) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    // Keep a rollback guard alive through COMMIT. Deferred constraints or
    // lock contention can reject COMMIT while leaving the transaction open.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| SqlError::internal(format!("Failed to begin catalog transaction: {e}")))?;
    let result = initialize(&tx).and_then(|()| {
        tx.execute_batch("COMMIT;")
            .map_err(|e| SqlError::internal(format!("Failed to commit catalog transaction: {e}")))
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
