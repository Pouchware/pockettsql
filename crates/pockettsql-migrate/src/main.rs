use std::collections::HashMap;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use pockettsql_migrate::{BacpacMigrateOptions, LiveMigrateOptions, migrate_bacpac, migrate_live};
use pockettsql_tds::{TdsClient, TdsClientConfig, TdsEncryptMode};

#[derive(Debug, Parser)]
#[command(
    name = "pockettsql-migrate",
    version,
    about = "Migrate SQL Server databases (live MS-TDS or .bacpac) into pockettsql"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EncryptArg {
    Disable,
    Optional,
    Require,
    Strict,
}

impl From<EncryptArg> for TdsEncryptMode {
    fn from(v: EncryptArg) -> Self {
        match v {
            EncryptArg::Disable => TdsEncryptMode::Disable,
            EncryptArg::Optional => TdsEncryptMode::Optional,
            EncryptArg::Require => TdsEncryptMode::Require,
            EncryptArg::Strict => TdsEncryptMode::Strict,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Migrate one or more databases directly from a live SQL Server instance over MS-TDS.
    Live {
        /// SQL Server URL (sqlserver://user:pass@host:port?...) or ADO.NET connection string.
        #[arg(long)]
        source: String,

        /// Comma-separated database names to migrate (defaults to --all-user-dbs if omitted).
        #[arg(long, value_delimiter = ',')]
        databases: Vec<String>,

        /// Migrate all non-system user databases (database_id > 4).
        #[arg(long, default_value_t = false)]
        all_user_dbs: bool,

        /// Target PocketTSQL data directory. Stop all processes using it before import.
        #[arg(long, default_value = "./data")]
        data_dir: PathBuf,

        /// Replace each existing target only after its import succeeds.
        #[arg(long, default_value_t = false)]
        replace: bool,

        /// Inspect schema and validate DDL/modules without writing target DB files.
        #[arg(long, default_value_t = false)]
        dry_run: bool,

        /// Verify row counts and all projected row values after loading.
        #[arg(long, default_value_t = false)]
        verify: bool,

        /// Override TLS encryption mode (disable, optional, require, strict).
        #[arg(long, value_enum)]
        encrypt: Option<EncryptArg>,

        /// Trust self-signed or private server TLS certificates.
        #[arg(long)]
        trust_server_cert: bool,

        /// Rows per transaction/page batch.
        #[arg(long, default_value_t = 2000)]
        batch_size: usize,

        /// Fail migration if any view/function/procedure/trigger fails to compile.
        #[arg(long, default_value_t = false)]
        strict_modules: bool,

        /// Rename source database(s) into target database(s): SRC=DST (repeatable).
        #[arg(long = "rename-db", value_name = "SRC=DST")]
        rename_db: Vec<String>,

        /// Skip copying row data for matching table(s) (schema.table or table, repeatable; schema/indexes/FKs still created).
        #[arg(long = "exclude-table-data", value_name = "TABLE")]
        exclude_table_data: Vec<String>,

        /// Output structured JSON report.
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Import a Microsoft DacFx .bacpac package offline into pockettsql.
    Bacpac {
        /// Path to the input .bacpac file.
        #[arg(long)]
        input: PathBuf,

        /// Target database name (defaults to the .bacpac file stem).
        #[arg(long)]
        db: Option<String>,

        /// Target PocketTSQL data directory. Stop all processes using it before import.
        #[arg(long, default_value = "./data")]
        data_dir: PathBuf,

        /// Replace each existing target only after its import succeeds.
        #[arg(long, default_value_t = false)]
        replace: bool,

        /// Check model, archive mappings and BCP values without writing target DB files.
        #[arg(long, default_value_t = false)]
        dry_run: bool,

        /// Compare every decoded .BCP row with the target. Requires table-sized memory.
        #[arg(long, default_value_t = false)]
        verify: bool,

        /// Rows per INSERT batch transaction.
        #[arg(long, default_value_t = 2000)]
        batch_size: usize,

        /// Fail import if any view/function/procedure/trigger fails to compile.
        #[arg(long, default_value_t = false)]
        strict_modules: bool,

        /// Output structured JSON report.
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Assess T-SQL script (.sql) or DacFx (.bacpac) compatibility for pockettsql (Babelfish Compass equivalent).
    Assess {
        /// Path to an input .sql script or .bacpac package.
        #[arg(long)]
        input: Option<PathBuf>,

        /// Optional live SQL Server URL to assess its modules/tables.
        #[arg(long)]
        source: Option<String>,

        /// Output format: text or json.
        #[arg(long, default_value = "text")]
        format: String,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.cmd {
        Command::Live {
            source,
            databases,
            all_user_dbs,
            data_dir,
            replace,
            dry_run,
            verify,
            encrypt,
            trust_server_cert,
            batch_size,
            strict_modules,
            rename_db,
            exclude_table_data,
            json,
        } => {
            let mut rename_dbs = HashMap::new();
            for entry in rename_db {
                let Some((src, dst)) = entry.split_once('=') else {
                    return Err(std::io::Error::other(format!(
                        "Invalid --rename-db value '{entry}': expected SRC=DST"
                    ))
                    .into());
                };
                let src_t = src.trim();
                let dst_t = dst.trim();
                if src_t.is_empty() || dst_t.is_empty() {
                    return Err(std::io::Error::other(format!(
                        "Invalid --rename-db value '{entry}': both source and target names must be non-empty"
                    ))
                    .into());
                }
                rename_dbs.insert(src_t.to_string(), dst_t.to_string());
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let opts = LiveMigrateOptions {
                source,
                databases,
                all_user_dbs,
                data_dir,
                replace,
                dry_run,
                verify,
                encrypt: encrypt.map(Into::into),
                trust_server_certificate: if trust_server_cert { Some(true) } else { None },
                batch_size,
                strict_modules,
                rename_dbs,
                exclude_table_data,
            };
            let rep = rt.block_on(migrate_live(&opts)).map_err(|e| {
                std::io::Error::other(format!("Migration failed [{}]: {}", e.number, e.message))
            })?;
            report_result(&rep, json)?;
            return Ok(());
        }
        Command::Bacpac {
            input,
            db,
            data_dir,
            replace,
            dry_run,
            verify,
            batch_size,
            strict_modules,
            json,
        } => {
            let opts = BacpacMigrateOptions {
                input_path: input,
                database: db,
                data_dir,
                replace,
                dry_run,
                verify,
                batch_size,
                strict_modules,
            };
            let rep = migrate_bacpac(&opts).map_err(|e| {
                std::io::Error::other(format!("BACPAC import failed [{}]: {}", e.number, e.message))
            })?;
            report_result(&rep, json)?;
        }
        Command::Assess {
            input,
            source,
            format,
        } => {
            let report = if let Some(path) = input {
                pockettsql_migrate::assess_file(&path).map_err(std::io::Error::other)?
            } else if let Some(src) = source {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let cfg = TdsClientConfig::parse(&src)
                    .map_err(|e| std::io::Error::other(e.message))?;
                let combined_sql = rt
                    .block_on(async move {
                        let mut client = TdsClient::connect(cfg.clone()).await?;
                        let mut dbs = pockettsql_migrate::list_user_databases(&mut client).await?;
                        if dbs.is_empty() && !cfg.database.eq_ignore_ascii_case("master") {
                            dbs.push(cfg.database.clone());
                        }
                        let mut sql_buf = String::new();
                        for db_name in &dbs {
                            let ext = pockettsql_migrate::extract_live_database(&mut client, db_name)
                                .await?;
                            for t in &ext.tables {
                                sql_buf.push_str(&pockettsql_migrate::ddl_emit::emit_create_table(t)?);
                                sql_buf.push_str("\nGO\n");
                            }
                            for m in &ext.modules {
                                sql_buf.push_str(&m.definition);
                                sql_buf.push_str("\nGO\n");
                            }
                        }
                        Ok::<String, pockettsql_types::SqlError>(sql_buf)
                    })
                    .map_err(|e| std::io::Error::other(e.message))?;
                pockettsql_migrate::assess_sql_text(&src, &combined_sql)
            } else {
                return Err(std::io::Error::other(
                    "pockettsql-migrate assess requires --input <path> or --source <tds_url>",
                )
                .into());
            };
            if format.eq_ignore_ascii_case("json") {
                println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
            } else {
                print!("{}", report.format_text());
            }
        }
    }
    Ok(())
}

fn print_report(rep: &pockettsql_migrate::MigrationReport, json: bool) {
    if json {
        println!("{}", serde_json::to_string_pretty(rep).unwrap_or_default());
        return;
    }
    println!(
        "pockettsql-migrate ({}, dry_run={}): {} database(s)",
        rep.mode,
        rep.dry_run,
        rep.databases.len()
    );
    for db in &rep.databases {
        let total_rows: usize = db.tables.iter().map(|t| t.rows_loaded).sum();
        println!(
            "  [{}] tables={} rows={} modules_applied={} warnings={}",
            db.database,
            db.tables.len(),
            total_rows,
            db.modules_applied,
            db.warnings.len()
        );
        for t in &db.tables {
            if let Some(v) = &t.verification {
                let tag = if v.rows_matched { "OK" } else { "MISMATCH" };
                println!(
                    "    {}.{}: {} rows [verify: {tag}]",
                    t.schema, t.name, t.rows_loaded
                );
            }
        }
        for w in &db.warnings {
            eprintln!("    WARNING [{}] {}: {}", w.category, w.object_name, w.message);
        }
    }
}

fn report_result(rep: &pockettsql_migrate::MigrationReport, json: bool) -> std::io::Result<()> {
    print_report(rep, json);
    if rep.databases.iter().flat_map(|db| &db.tables)
        .any(|t| t.verification.as_ref().is_some_and(|v| !v.rows_matched)) {
        return Err(std::io::Error::other("Migration verification failed."));
    }
    Ok(())
}
