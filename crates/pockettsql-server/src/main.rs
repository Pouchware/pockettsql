mod allocator;

use std::fmt as std_fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use clap::Parser;
use pockettsql_catalog::{FileIoPolicy, StorageConfig, SyncMode};
use pockettsql_server::{
    ClusterConfig, ServerOptions, ServerStorage, register_allocator_collect,
    run_healthcheck_probe, start_server_with_shutdown,
};
use pockettsql_tds::{FedAuthConfig, TlsPolicy};
use pockettsql_types::SqlServerVersion;
use tracing::Subscriber;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::registry::LookupSpan;

#[derive(Debug, Parser)]
#[command(name = "pockettsql-server", version, about = "SQLite-backed SQL Server (TDS 7.4 / 8.0) runtime")]
struct Cli {
    #[arg(long, default_value = "127.0.0.1")]
    host: IpAddr,

    #[arg(long, default_value_t = 1433)]
    port: u16,

    #[arg(long, default_value = "./data")]
    data_dir: PathBuf,

    #[arg(long, default_value_t = false)]
    memory: bool,

    #[arg(long)]
    health_port: Option<u16>,

    #[arg(long)]
    tls_cert: Option<PathBuf>,

    #[arg(long)]
    tls_key: Option<PathBuf>,

    #[arg(long)]
    sa_password: Option<String>,

    #[arg(long, default_value_t = false)]
    allow_insecure_no_password: bool,

    #[arg(long, default_value_t = false)]
    require_tls: bool,

    #[arg(long, default_value_t = false)]
    require_tds8: bool,

    #[arg(long)]
    backup_dir: Option<PathBuf>,

    #[arg(long)]
    bulk_dir: Option<PathBuf>,

    #[arg(long, default_value_t = false)]
    disable_file_io: bool,

    #[arg(long, default_value_t = 1024)]
    max_connections: usize,

    #[arg(long, default_value_t = 20)]
    max_login_failures_per_min: u32,

    #[arg(long, default_value_t = 64)]
    max_message_mb: usize,

    #[arg(long, default_value_t = 15)]
    handshake_timeout_secs: u64,

    #[arg(long, default_value_t = 0)]
    idle_timeout_secs: u64,

    #[arg(long, default_value_t = 0)]
    query_timeout_secs: u64,

    #[arg(long, default_value = "normal")]
    synchronous: String,

    #[arg(long, default_value_t = -128)]
    cache_size_kb: i64,

    #[arg(long, default_value_t = 1000)]
    wal_autocheckpoint: i64,

    #[arg(long, default_value_t = 1000)]
    group_commit_us: u64,

    #[arg(long, default_value_t = 60)]
    wal_checkpoint_secs: u64,

    #[arg(long, default_value_t = 15)]
    shutdown_timeout_secs: u64,

    #[arg(long, default_value_t = 500)]
    slow_query_ms: u64,

    #[arg(long, default_value_t = 64)]
    work_mem_mb: usize,

    #[arg(long)]
    healthcheck: Option<String>,

    #[arg(long, default_value_t = false)]
    log_json: bool,

    #[arg(long, default_value = "2022")]
    sql_version: String,

    #[arg(long)]
    wal_archive_dir: Option<PathBuf>,

    #[arg(long)]
    replication_port: Option<u16>,

    #[arg(long)]
    cluster_node_id: Option<u64>,

    #[arg(long)]
    cluster_peers: Option<String>,

    #[arg(long)]
    raft_state_dir: Option<PathBuf>,

    #[arg(long)]
    tde_master_key: Option<String>,

    #[arg(long)]
    fedauth_issuer: Option<String>,

    #[arg(long)]
    fedauth_audience: Option<String>,

    #[arg(long)]
    fedauth_hs256_secret: Option<String>,

    #[arg(long)]
    fedauth_rsa_pub_pem: Option<PathBuf>,

    #[arg(long)]
    fedauth_jwks_url: Option<String>,

    #[arg(long)]
    fedauth_spn: Option<String>,

    #[arg(long)]
    fedauth_sts_url: Option<String>,
}

struct JsonVisitor(serde_json::Map<String, serde_json::Value>);

impl tracing::field::Visit for JsonVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std_fmt::Debug) {
        self.0.insert(
            field.name().to_string(),
            serde_json::Value::String(format!("{value:?}")),
        );
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(
            field.name().to_string(),
            serde_json::Value::String(value.to_string()),
        );
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.0
            .insert(field.name().to_string(), serde_json::Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.0
            .insert(field.name().to_string(), serde_json::Value::Number(value.into()));
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.0
            .insert(field.name().to_string(), serde_json::Value::Bool(value));
    }
}

struct JsonEventFormat;

impl<S, N> FormatEvent<S, N> for JsonEventFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std_fmt::Result {
        let meta = event.metadata();
        let mut fields = serde_json::Map::new();
        fields.insert(
            "level".into(),
            serde_json::Value::String(meta.level().to_string()),
        );
        fields.insert(
            "target".into(),
            serde_json::Value::String(meta.target().to_string()),
        );
        let mut visitor = JsonVisitor(fields);
        event.record(&mut visitor);
        writeln!(writer, "{}", serde_json::Value::Object(visitor.0))
    }
}

// Client connections run on dedicated per-core I/O shard threads; `main` only drives
// the accept loop, optional health endpoint, and periodic checkpoint timer.
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    allocator::configure_startup();
    register_allocator_collect(allocator::collect);
    let cli = Cli::parse();
    if let Some(url) = cli.healthcheck.as_deref() {
        run_healthcheck_probe(url).await?;
        return Ok(());
    }
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if cli.log_json {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .event_format(JsonEventFormat)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let sa_password = cli
        .sa_password
        .or_else(|| std::env::var("MSSQL_SA_PASSWORD").ok());
    if !cli.host.is_loopback() && sa_password.is_none() && !cli.allow_insecure_no_password {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Refusing to bind non-loopback address without --sa-password or MSSQL_SA_PASSWORD (pass --allow-insecure-no-password to override)",
        )
        .into());
    }

    let synchronous = match cli.synchronous.to_ascii_lowercase().as_str() {
        "full" => SyncMode::Full,
        "normal" => SyncMode::Normal,
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid --synchronous value '{other}': expected 'normal' or 'full'"),
            )
            .into());
        }
    };
    let tls_policy = if cli.require_tds8 {
        TlsPolicy::RequireTds8
    } else if cli.require_tls {
        TlsPolicy::RequireTls
    } else {
        TlsPolicy::Optional
    };

    let addr = SocketAddr::new(cli.host, cli.port);
    let storage = if cli.memory {
        ServerStorage::Memory
    } else {
        ServerStorage::Directory(cli.data_dir)
    };

    let sql_version = SqlServerVersion::parse_profile(&cli.sql_version).map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, e)
    })?;

    let cluster = if let (Some(node_id), Some(rep_port)) = (cli.cluster_node_id, cli.replication_port)
    {
        let mut peers = Vec::new();
        if let Some(raw) = &cli.cluster_peers {
            for item in raw.split(',').filter(|s| !s.trim().is_empty()) {
                let Some((id_s, addr_s)) = item.trim().split_once('=') else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("Invalid --cluster-peers entry '{item}': expected id=host:port"),
                    )
                    .into());
                };
                let pid: u64 = id_s.parse()?;
                let paddr: SocketAddr = addr_s.parse()?;
                peers.push((pid, paddr));
            }
        }
        Some(ClusterConfig {
            node_id,
            listen_addr: SocketAddr::new(cli.host, rep_port),
            peers,
            state_dir: cli.raft_state_dir,
        })
    } else {
        None
    };

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (bound, health, handle) = start_server_with_shutdown(
        ServerOptions {
            addr,
            storage,
            health_port: cli.health_port,
            tls_cert: cli.tls_cert,
            tls_key: cli.tls_key,
            sa_password,
            sql_version,
            tls_policy,
            max_connections: if cli.max_connections == 0 {
                None
            } else {
                Some(cli.max_connections)
            },
            max_message_bytes: cli.max_message_mb.max(1) * 1024 * 1024,
            handshake_timeout: std::time::Duration::from_secs(cli.handshake_timeout_secs.max(1)),
            idle_timeout: (cli.idle_timeout_secs > 0)
                .then(|| std::time::Duration::from_secs(cli.idle_timeout_secs)),
            query_timeout: (cli.query_timeout_secs > 0)
                .then(|| std::time::Duration::from_secs(cli.query_timeout_secs)),
            max_login_failures_per_min: (cli.max_login_failures_per_min > 0)
                .then_some(cli.max_login_failures_per_min),
            storage_config: StorageConfig {
                synchronous,
                cache_size_kb: cli.cache_size_kb,
                wal_autocheckpoint: cli.wal_autocheckpoint,
                group_commit_window_us: cli.group_commit_us,
            },
            file_io_policy: FileIoPolicy {
                allow_file_io: !cli.disable_file_io,
                backup_dir: cli.backup_dir,
                bulk_dir: cli.bulk_dir,
            },
            wal_checkpoint_interval: (cli.wal_checkpoint_secs > 0)
                .then(|| std::time::Duration::from_secs(cli.wal_checkpoint_secs)),
            shutdown_timeout: std::time::Duration::from_secs(cli.shutdown_timeout_secs),
            slow_query_threshold_ms: cli.slow_query_ms,
            work_mem_bytes: cli.work_mem_mb.max(1).saturating_mul(1024 * 1024),
            wal_archive_dir: cli.wal_archive_dir,
            cluster,
            tde_master_key: cli
                .tde_master_key
                .or_else(|| std::env::var("MSSQL_TDE_MASTER_KEY").ok()),
            fedauth: if cli.fedauth_hs256_secret.is_some()
                || cli.fedauth_rsa_pub_pem.is_some()
                || cli.fedauth_jwks_url.is_some()
                || cli.fedauth_issuer.is_some()
                || cli.fedauth_audience.is_some()
            {
                let rsa_pem = match cli.fedauth_rsa_pub_pem {
                    Some(p) => Some(std::fs::read_to_string(p)?),
                    None => None,
                };
                Some(FedAuthConfig {
                    issuer: cli.fedauth_issuer,
                    audience: cli.fedauth_audience,
                    hs256_secret: cli.fedauth_hs256_secret,
                    rsa_pub_pem: rsa_pem,
                    jwks_url: cli.fedauth_jwks_url,
                    spn: cli.fedauth_spn,
                    sts_url: cli.fedauth_sts_url,
                    ..Default::default()
                })
            } else {
                None
            },
        },
        shutdown_rx,
    )
    .await?;
    // Reclaim startup allocation spikes (collation table build, catalog bootstrap,
    // Argon2id hashing) immediately so zero-client idle RSS settles at its floor.
    allocator::collect(true);
    println!("pockettsql-server listening on {bound}");
    if let Some(h) = health {
        println!("pockettsql-server health endpoint on http://{h}/healthz (and /readyz, /metrics)");
    }

    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
    }
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(cli.shutdown_timeout_secs.saturating_add(5)),
        handle,
    )
    .await;
    Ok(())
}
