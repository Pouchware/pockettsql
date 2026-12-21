pub mod assess;
pub mod bacpac;
pub mod ddl_emit;
pub mod live;
pub mod loader;
pub mod model;

pub use assess::{AssessFinding, AssessReport, AssessSeverity, assess_file, assess_sql_text};

pub use bacpac::{BacpacMigrateOptions, decode_bcp_rows, migrate_bacpac, parse_bacpac_model};
pub use live::{LiveMigrateOptions, extract_live_database, list_user_databases, migrate_live};
pub use model::{
    DatabaseMigrationResult, MigratedDatabase, MigrationReport, MigrationWarning,
    TableMigrationSummary, VerifyTableResult,
};

mod verification;
mod staging;
