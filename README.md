<picture>
  <source media="(prefers-color-scheme: dark)" srcset="brand/v2/banner-dark.png">
  <img alt="PocketTSQL — We taught SQLite to speak T-SQL." src="brand/v2/banner-light.png" width="100%">
</picture>

**PocketTSQL runs T-SQL on SQLite.** Keep your SQL Server driver and start an in-memory database for each test run, persist data locally, or embed the engine in Rust. You can run it without installing SQL Server or Docker.

[Quick start](#quick-start) · [Documentation](https://pockettsql.com/docs/) · [Compatibility](#compatibility) · [Benchmarks](#performance-vs-sql-server-2022--2025-in-docker) · [Migration](#migration) · [Contributing](CONTRIBUTING.md) · [Discussions](https://github.com/Pouchware/pockettsql/discussions)

> **Development preview.** Start with local development and integration tests. Before relying on a workload, compare its behavior with SQL Server and verify backup and restore on a copy of your data. See [known differences](#compatibility) and [security guidance](SECURITY.md).

## Quick start

Install [stable Rust](https://rustup.rs/) and [Microsoft’s Go version of `sqlcmd`](https://github.com/microsoft/go-sqlcmd#installation). The examples use a POSIX shell. To install a published package instead of building from source (Docker, Cargo, NuGet, or Homebrew), see [Choose how to run](https://github.com/Pouchware/pockettsql#choose-how-to-run).

### 1. Start a temporary database

```console
git clone https://github.com/Pouchware/pockettsql.git
cd pockettsql
MSSQL_SA_PASSWORD='LocalDemo42!' cargo run --locked -p pockettsql-server -- \
  --memory --host 127.0.0.1 --port 14333
```

Wait for the server to report that it is listening, then leave this terminal open. The example uses port **14333** so you can keep a local SQL Server instance on its usual port, 1433.

### 2. Run a T-SQL query

In another terminal, connect to the server.

```console
SQLCMDPASSWORD='LocalDemo42!' sqlcmd -S 127.0.0.1,14333 -U sa -N disable
```

At the `sqlcmd` prompt, paste the following T-SQL, including `GO` on its own line.

```sql
DECLARE @scores TABLE (player NVARCHAR(20), points INT);
INSERT INTO @scores VALUES (N'Ada', 42), (N'Lin', 57);
SELECT TOP (1) player, points FROM @scores ORDER BY points DESC;
GO
```

```text
player               points
-------------------- -----------
Lin                           57
```

The table variable lasts for one batch, so you can rerun the query. Type `exit` to close `sqlcmd`. Press Ctrl+C in the server terminal to discard the in-memory database.

### 3. Connect your application

For a local .NET application using Microsoft.Data.SqlClient, Dapper, or EF Core, use this connection string while the server is running.

```text
Server=127.0.0.1,14333;Database=master;User Id=sa;Password=LocalDemo42!;Encrypt=False;
```

The demo password and unencrypted connection are for loopback testing only. Use your own credentials and configure TLS before accepting remote connections.

## Choose how to run

### Install from a package

These POSIX examples use the same temporary login and port as the quick start. Choose one, then [run the query](#2-run-a-t-sql-query).

<!-- packages: live -->

#### Docker

```bash
docker run --rm -p 127.0.0.1:14333:1433 \
  -e MSSQL_SA_PASSWORD='LocalDemo42!' \
  pouchware/pockettsql:0.1.1 \
  --host 0.0.0.0 --memory --port 1433 --health-port 8080
```

#### Cargo

```bash
cargo install pockettsql-server --locked --version 0.1.1
MSSQL_SA_PASSWORD='LocalDemo42!' pockettsql-server \
  --memory --host 127.0.0.1 --port 14333
```

#### NuGet

Requires the .NET 10 SDK and the global tools directory on PATH.

```bash
dotnet tool install --global PocketTSQL --version 0.1.1
MSSQL_SA_PASSWORD='LocalDemo42!' pockettsql \
  --memory --host 127.0.0.1 --port 14333
```

#### Homebrew

```bash
brew install pouchware/tap/pockettsql
MSSQL_SA_PASSWORD='LocalDemo42!' pockettsql-server \
  --memory --host 127.0.0.1 --port 14333
```

### Storage and embedding

| Use case | How to start |
| --- | --- |
| Isolated test run | Start a fresh server with `--memory` for each run. |
| Local development | Replace `--memory` with `--data-dir ./data`. Restart with the same directory to reopen your databases. |
| Embedded Rust application | Create an `Instance`, open an engine session, and execute batches in-process. See the [Rust integration test](crates/pockettsql-engine/tests/engine_core_test.rs). |

When using `ROWVERSION`, keep the hidden `.pockettsql-rowversions.sqlite` file with your data directory. It reserves values across crashes. A database-only backup omits these reservations. After restoring to a different directory, refresh any saved concurrency tokens before writing. See the [recovery notes](docs/correctness.md#recovery-of-in-flight-allocations-after-process-death).

### Build with Docker

Build the [image](Dockerfile) from the repository root. Stop the quick-start server first to free port 14333.

```console
docker build -t pockettsql .
docker run --rm -p 127.0.0.1:14333:1433 -e MSSQL_SA_PASSWORD='LocalDemo42!' \
  pockettsql --host 0.0.0.0 --port 1433 --memory --health-port 8080
```

## Performance vs. SQL Server 2022 & 2025 in Docker

This test compares native PocketTSQL with SQL Server 2022 and SQL Server 2025 in Docker sequentially on the same homogeneous Linux x86_64 VM (`--min-cpu-platform="Intel Ice Lake"`, `0` CPU steal ticks across all three runs). We did not benchmark managed services such as Azure SQL Database, Azure SQL Managed Instance or Amazon RDS for SQL Server. These numbers cannot predict performance on those services or isolate the cost of Docker.

With 64 clients, PocketTSQL served **140,303 point reads per second** versus **37,327** for SQL Server 2022 and **35,166** for SQL Server 2025 in Docker. The gap varied by workload. For concurrent updates the same setup measured **15,261** versus **14,364** (2022) and **16,462** (2025) operations per second.

All three engines ran sequentially on the same Linux x86_64 VM (GCP `n2-standard-8`, 8 homogeneous Intel Xeon Ice Lake vCPUs @ 2.60 GHz, 31 GiB RAM, `pd-ssd`, Ubuntu 24.04 LTS). The client used `go-mssqldb v1.12.0` with one million rows and a secondary index. Throughput tests used a 10-second warmup and three 60-second runs. PocketTSQL (`06c7790e`) used WAL with `--synchronous full`. SQL Server 2022 and 2025 used their official container images with host networking.

| Metric / Workload (1M rows, median of 3 × 60s runs) | PocketTSQL (`WAL full`, strict fsync) | SQL Server 2022 (`--network=host`) | SQL Server 2025 (`--network=host`) | Comparison vs. 2022 / 2025 |
| --- | ---: | ---: | ---: | --- |
| **Artifact size** | **23.8 MiB** stripped binary | **2.2 GB** Docker image | **2.2 GB** Docker image | **94x smaller** |
| **Cold start to first `SELECT 1`** | **56 ms** fresh (**22 ms** reopen) | **4,373 ms** (4.4 s) | **5,533 ms** (5.5 s) | **78x / 99x faster** |
| **Idle / under load (64 clients)** | **3.69 MiB** idle (`20.0 MiB` `VmRSS`) / **15.9 MiB** `RssAnon` | **846.1 MiB** / **4.75 GiB** container RAM | **600.7 MiB** / **4.47 GiB** container RAM | Different memory metrics |
| **1M-row + secondary index seed** | **49.54 s** | **84.46 s** | **123.18 s** | **1.7x / 2.5x faster** |
| **64-conn 80/20 Mixed OLTP** *(~11.5M ops)* | **63,777 QPS** (p50 `226 µs`, p99 `4.76 ms`, p99.9 `6.20 ms`) | **30,191 QPS** (p50 `1.42 ms`, p99 `8.44 ms`, p99.9 `21.76 ms`) | **29,107 QPS** (p50 `1.67 ms`, p99 `7.48 ms`, p99.9 `22.92 ms`) | **2.11x / 2.19x QPS** |
| **64-conn Point `SELECT`** *(~25.3M ops)* | **140,303 QPS** (p50 `215 µs`, p99 `3.34 ms`, p99.9 `5.15 ms`) | **37,327 QPS** (p50 `1.64 ms`, p99 `3.43 ms`, p99.9 `6.33 ms`) | **35,166 QPS** (p50 `1.78 ms`, p99 `3.33 ms`, p99.9 `4.42 ms`) | **3.76x / 3.99x QPS** |
| **16-conn Index Range `SELECT` (10 rows)** *(~15.0M ops)* | **83,151 QPS** (p50 `129 µs`, p99 `929 µs`, p99.9 `1.70 ms`) | **24,249 QPS** (p50 `626 µs`, p99 `1.35 ms`, p99.9 `2.34 ms`) | **22,352 QPS** (p50 `689 µs`, p99 `1.38 ms`, p99.9 `1.99 ms`) | **3.43x / 3.72x QPS** |
| **64-conn Concurrent `UPDATE` (100% writes)** *(~2.74M ops)* | **15,261 QPS** (p50 `3.77 ms`, p99 `4.97 ms`, p99.9 `204.80 ms`) | **14,364 QPS** (p50 `3.47 ms`, p99 `27.90 ms`, p99.9 `68.73 ms`) | **16,462 QPS** (p50 `3.02 ms`, p99 `22.87 ms`, p99.9 `59.92 ms`) | **1.06x / 0.93x QPS, 4.6–5.6x lower p99** |
| **1M-row Full-Table `GROUP BY`** *(5 runs median)* | **18.73 ms** (`min 17.99 ms`, `max 23.26 ms`) | **27.55 ms** (`min 26.71 ms`, `max 69.79 ms`) | **23.78 ms** (`min 23.02 ms`, `max 225.73 ms`) | **1.47x / 1.27x faster** |

The memory figures compare process and container metrics, which account for memory differently. The [performance guide](docs/performance.md) includes run-to-run variation, latency percentiles and reproduction commands for the [Go benchmark](tests/go-compat/cmd/bench/main.go).

## Compatibility

PocketTSQL speaks TDS 7.4 and 8.0, the wire protocol used by SQL Server clients. The repository includes client tests for [.NET](tests/dotnet-compat), [Node.js](tests/node-compat), and [Go](tests/go-compat).

| Area | Coverage | What to verify |
| --- | --- | --- |
| SQL Server drivers | Tested | .NET, Node.js and Go suites cover common client operations. |
| T-SQL | Partial | Test your procedures, triggers, JSON, XML and window queries. |
| SQL Server 2016–2025 and Azure profiles | Partial | Profiles affect SQL behavior. They do not reproduce a deployment. |
| Columnstore and memory-optimized tables | Syntax and catalog only | Storage uses SQLite B-trees. |
| CLR assemblies and native Windows SSPI | Unsupported | Use SQL Server for these workloads. |

- **T-SQL** includes stored procedures, triggers, table-valued parameters, window functions, and JSON and XML queries.
- **Version profiles** select SQL Server behavior with `--sql-version`. Choose `2016`, `2017`, `2019`, `2022`, `2025`, or `azure`. Each database also has a compatibility level.
- **Storage** uses SQLite B-trees. Queries, locking, and performance can differ from SQL Server. Columnstore and memory-optimized table declarations do not provide SQL Server’s native storage engines.

**Identity values after rollback.** PocketTSQL preserves allocated numbers for permanent `INT IDENTITY(1,1) PRIMARY KEY` tables on explicit rollback, including rollback to a savepoint. [SQL Server consumes that value even on rollback](https://learn.microsoft.com/en-us/sql/t-sql/functions/scope-identity-transact-sql). Verify failed inserts, disconnects and concurrent retries on SQL Server.

**Nullable unique keys.** Newly created permanent tables and indexes check duplicate NULL keys. A filtered unique index with `WHERE v IS NOT NULL` still permits multiple NULLs. Recreate old test schemas to pick up this check. Existing databases are not migrated automatically.

**Arithmetic.** The test suite checks error 8115 on overflowing INT projections and intermediate calculations. Do not infer identical behavior for all numeric types, aggregates or session settings.

PocketTSQL cannot execute CLR assemblies or perform native Windows SSPI authentication. If your application depends on specific SQL Server behavior, run its tests against both engines. The [testing guide](docs/testing.md) includes differential tests against SQL Server.

## Migration

Start with a compatibility report for your schema. Replace `schema.sql` with the path to your script or DacFx `.bacpac` file.

```console
cargo run -p pockettsql-migrate -- assess --input "schema.sql" --format text
```

To preview an offline import without writing database files, run a dry run.

```console
cargo run -p pockettsql-migrate -- bacpac --input "AppDb.bacpac" --dry-run
```

To import into a new directory and verify row counts, run the following command. Start the server with `--data-dir ./imported` to open the imported database.

```console
cargo run -p pockettsql-migrate -- bacpac --input "AppDb.bacpac" \
  --db AppDb --data-dir ./imported --verify
```

For a direct connection to a running SQL Server instance, see `cargo run -p pockettsql-migrate -- live --help`.

## Development

Found a difference in query results? [Report a compatibility issue](https://github.com/Pouchware/pockettsql/issues/new?template=compatibility.yml) with a minimal batch. For a code change, start with [Contributing](CONTRIBUTING.md). Please [report security issues privately](SECURITY.md).

- [Architecture](ARCHITECTURE.md) covers the path from a TDS request to SQLite storage.
- [Testing](docs/testing.md) lists the Rust, driver, SQL Server, and Babelfish test commands.
- [Development notes](docs/development-notes.md) collect the crate guide and detailed feature history.

## License

PocketTSQL is available under the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at your option.

The [Babelfish test fixtures](tests/babelfish-suite/manifest.json) come from [babelfish_extensions](https://github.com/babelfish-for-postgresql/babelfish_extensions). Their [upstream licenses and notices](tests/babelfish-suite/upstream) are included separately.
