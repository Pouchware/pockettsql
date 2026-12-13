use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct MigratedDatabase {
    pub name: String,
    pub compatibility_level: i32,
    pub collation_name: Option<String>,
    pub schemas: Vec<String>,
    pub table_types: Vec<TableTypeDef>,
    pub sequences: Vec<SequenceDef>,
    pub synonyms: Vec<SynonymDef>,
    pub tables: Vec<TableDef>,
    pub modules: Vec<ModuleDef>,
    pub warnings: Vec<MigrationWarning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableTypeDef {
    pub schema: String,
    pub name: String,
    pub columns: Vec<ColumnDef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SequenceDef {
    pub schema: String,
    pub name: String,
    pub type_name: String,
    pub start_value: i64,
    pub increment: i64,
    pub current_value: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SynonymDef {
    pub schema: String,
    pub name: String,
    pub base_object_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableDef {
    pub schema: String,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub primary_key: Option<PrimaryKeyDef>,
    pub unique_constraints: Vec<UniqueConstraintDef>,
    pub check_constraints: Vec<CheckConstraintDef>,
    pub indexes: Vec<IndexDef>,
    pub foreign_keys: Vec<ForeignKeyDef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ColumnDef {
    pub name: String,
    pub type_name: String,
    pub max_length: i32,
    pub precision: u8,
    pub scale: u8,
    pub is_max: bool,
    pub nullable: bool,
    pub is_identity: bool,
    pub identity_seed: i64,
    pub identity_increment: i64,
    pub identity_last_value: Option<i64>,
    pub is_computed: bool,
    pub computed_definition: Option<String>,
    pub is_persisted: bool,
    pub default_definition: Option<String>,
    pub default_name: Option<String>,
    pub collation_name: Option<String>,
    pub masking_function: Option<String>,
}

impl ColumnDef {
    pub fn is_loadable(&self) -> bool {
        if self.is_computed {
            return false;
        }
        !matches!(
            self.type_name.to_ascii_lowercase().as_str(),
            "timestamp" | "rowversion"
        )
    }

    pub fn is_clr_spatial_or_hierarchy(&self) -> Option<&'static str> {
        match self.type_name.to_ascii_lowercase().as_str() {
            "hierarchyid" => Some("hierarchyid"),
            "geometry" => Some("geometry"),
            "geography" => Some("geography"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PrimaryKeyDef {
    pub name: String,
    pub columns: Vec<IndexColumnDef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UniqueConstraintDef {
    pub name: String,
    pub columns: Vec<IndexColumnDef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckConstraintDef {
    pub name: String,
    pub definition: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexColumnDef {
    pub name: String,
    pub descending: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexDef {
    pub name: String,
    pub is_unique: bool,
    pub is_primary_key: bool,
    pub is_unique_constraint: bool,
    pub columns: Vec<IndexColumnDef>,
    pub included_columns: Vec<String>,
    pub filter_definition: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForeignKeyDef {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub delete_action: String,
    pub update_action: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ModuleKind {
    View,
    Function,
    Procedure,
    Trigger,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModuleDef {
    pub schema: String,
    pub name: String,
    pub kind: ModuleKind,
    pub definition: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MigrationWarning {
    pub category: String,
    pub object_name: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableMigrationSummary {
    pub schema: String,
    pub name: String,
    pub rows_loaded: usize,
    pub verification: Option<VerifyTableResult>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyTableResult {
    pub source_rows: usize,
    pub target_rows: usize,
    pub rows_matched: bool,
    pub sample_mismatch: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DatabaseMigrationResult {
    pub database: String,
    pub tables: Vec<TableMigrationSummary>,
    pub modules_applied: usize,
    pub warnings: Vec<MigrationWarning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MigrationReport {
    pub mode: String,
    pub dry_run: bool,
    pub databases: Vec<DatabaseMigrationResult>,
}
