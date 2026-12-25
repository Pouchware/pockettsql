<picture>
  <source media="(prefers-color-scheme: dark)" srcset="brand/v2/banner-dark.png">
  <img alt="PocketTSQL — We taught SQLite to speak T-SQL." src="brand/v2/banner-light.png" width="100%">
</picture>

**PocketTSQL runs T-SQL on SQLite.** Keep your SQL Server driver and start an in-memory database for each test run, persist data locally, or embed the engine in Rust. You can run it without installing SQL Server or Docker.

[Quick start](#quick-start) · [Documentation](https://pockettsql.com/docs/) · [Compatibility](#compatibility) · [Benchmarks](#performance-vs-sql-server-2022-in-docker) · [Migration](#migration) · [Contributing](CONTRIBUTING.md) · [Discussions](https://github.com/Pouchware/pockettsql/discussions)

> **Development preview.** Start with local development and integration tests. Before relying on a workload, compare its behavior with SQL Server and verify backup and restore on a copy of your data. See [known differences](#compatibility) and [security guidance](SECURITY.md).

## Quick start

Install [stable Rust](https://rustup.rs/) and [Microsoft’s Go version of `sqlcmd`](https://github.com/microsoft/go-sqlcmd#installation). The examples use a POSIX shell. To use Docker instead of Rust, clone the repository below, then follow the [Docker instructions](https://github.com/Pouchware/pockettsql#choose-how-to-run) before running the query.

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

**Coming with v0.1.0.** Until the packages are published, use the [source quick start](#quick-start) or [build the Docker image](#build-with-docker). These POSIX examples use the same temporary login and port as the quick start. Choose one, then [run the query](#2-run-a-t-sql-query).

<!-- packages: pending -->

#### Docker

```bash
docker run --rm -p 127.0.0.1:14333:1433 \
  -e MSSQL_SA_PASSWORD='LocalDemo42!' \
  pouchware/pockettsql:0.1.0 \
  --host 0.0.0.0 --memory --port 1433 --health-port 8080
```

#### Cargo

```bash
cargo install pockettsql-server --locked --version 0.1.0
MSSQL_SA_PASSWORD='LocalDemo42!' pockettsql-server \
  --memory --host 127.0.0.1 --port 14333
```

#### NuGet

Requires the .NET 10 SDK and the global tools directory on PATH.

```bash
dotnet tool install --global PocketTSQL --version 0.1.0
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

With 64 clients, PocketTSQL served **139,502 point reads per second** versus **31,950** for SQL Server 2022 and **34,898** for SQL Server 2025 in Docker. The gap varied by workload. For concurrent updates the same setup measured **19,351** versus **14,111** (2022) and **16,796** (2025) operations per second.

All three engines ran sequentially on the same Linux x86_64 VM (GCP `n2-standard-8`, 8 homogeneous Intel Xeon Ice Lake vCPUs @ 2.60 GHz, 31 GiB RAM, `pd-ssd`, Ubuntu 24.04 LTS). The client used `go-mssqldb v1.12.0` with one million rows and a secondary index. Throughput tests used a 10-second warmup and three 60-second runs. PocketTSQL (`64f0d524`) used WAL with `--synchronous full`. SQL Server 2022 and 2025 used their official container images with host networking.

| Metric / Workload (1M rows, median of 3 × 60s runs) | PocketTSQL (`WAL full`, strict fsync) | SQL Server 2022 (`--network=host`) | SQL Server 2025 (`--network=host`) | Comparison vs. 2022 / 2025 |
| --- | ---: | ---: | ---: | --- |
| **Artifact size** | **28.8 MiB** stripped binary | **2.2 GB** Docker image | **2.2 GB** Docker image | **78x smaller** |
| **Cold start to first `SELECT 1`** | **174 ms** | **4,663 ms** (4.7 s) | **5,026 ms** (5.0 s) | **26.8x / 28.9x faster** |
| **Idle / under load (64 clients)** | **49.1 MiB** idle (`69.4 MiB` `VmRSS`) / **410.2 MiB** `RssAnon` | **847.8 MiB** / **4.77 GiB** container RAM | **599.8 MiB** / **4.48 GiB** container RAM | Different memory metrics |
| **1M-row + secondary index seed** | **43.21 s** | **90.82 s** | **127.98 s** | **2.1x / 3.0x faster** |
| **64-conn 80/20 Mixed OLTP** *(~11.4M ops)* | **63,446 QPS** (p50 `292 µs`, p99 `4.87 ms`, p99.9 `6.58 ms`) | **26,051 QPS** (p50 `1.68 ms`, p99 `9.84 ms`, p99.9 `24.72 ms`) | **29,053 QPS** (p50 `1.66 ms`, p99 `7.45 ms`, p99.9 `24.01 ms`) | **2.44x / 2.18x QPS** |
| **64-conn Point `SELECT`** *(~25.1M ops)* | **139,502 QPS** (p50 `211 µs`, p99 `3.39 ms`, p99.9 `5.21 ms`) | **31,950 QPS** (p50 `1.92 ms`, p99 `4.02 ms`, p99.9 `6.51 ms`) | **34,898 QPS** (p50 `1.79 ms`, p99 `3.34 ms`, p99.9 `4.36 ms`) | **4.37x / 4.00x QPS** |
| **16-conn Index Range `SELECT` (10 rows)** *(~16.4M ops)* | **91,160 QPS** (p50 `125 µs`, p99 `851 µs`, p99.9 `1.60 ms`) | **21,865 QPS** (p50 `689 µs`, p99 `1.57 ms`, p99.9 `2.61 ms`) | **22,392 QPS** (p50 `691 µs`, p99 `1.36 ms`, p99.9 `1.95 ms`) | **4.17x / 4.07x QPS** |
| **64-conn Concurrent `UPDATE` (100% writes)** *(~3.47M ops)* | **19,351 QPS** (p50 `3.20 ms`, p99 `4.55 ms`, p99.9 `21.61 ms`) | **14,111 QPS** (p50 `3.75 ms`, p99 `23.90 ms`, p99.9 `58.48 ms`) | **16,796 QPS** (p50 `2.85 ms`, p99 `25.75 ms`, p99.9 `72.22 ms`) | **1.37x / 1.15x QPS, 5.3–5.7x lower p99** |
| **1M-row Full-Table `GROUP BY`** *(5 runs median)* | **31.13 ms** (`min 26.70 ms`, `max 40.97 ms`) | **28.93 ms** (`min 27.81 ms`, `max 73.80 ms`) | **22.98 ms** (`min 22.73 ms`, `max 237.88 ms`) | SQL Server faster median; lower max on PocketTSQL |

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
