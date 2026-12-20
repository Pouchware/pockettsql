<picture>
  <source media="(prefers-color-scheme: dark)" srcset="brand/v2/banner-dark.png">
  <img alt="PocketTSQL — We taught SQLite to speak T-SQL." src="brand/v2/banner-light.png" width="100%">
</picture>

PocketTSQL is a Rust database engine that runs T-SQL against SQLite. Connect with your existing SQL Server drivers, or embed the engine in a Rust application. No SQL Server or Docker installation required.

[Quick start](#quick-start) · [Performance](#performance-vs-sql-server-in-docker) · [Compatibility](#compatibility) · [Migration](#migration) · [Architecture](ARCHITECTURE.md) · [Testing](docs/testing.md)

## Quick start

You’ll need a current stable Rust toolchain and the Go version of Microsoft’s `sqlcmd`. The examples use a POSIX shell.

### 1. Start a temporary database

```console
git clone https://github.com/PocketTSQL/pockettsql.git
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

| Use case | How to start |
| --- | --- |
| Isolated test run | Start a fresh server with `--memory` for each run. |
| Local development | Replace `--memory` with `--data-dir ./data`. Restart with the same directory to reopen your databases. |
| Embedded Rust application | Create an `Instance`, open an engine session, and execute batches in-process. See the [Rust integration test](crates/pockettsql-engine/tests/engine_core_test.rs). |

Prefer Docker? Build the [image](Dockerfile) from the repository root. Stop the quick-start server first to free port 14333.

```console
docker build -t pockettsql .
docker run --rm -p 127.0.0.1:14333:1433 -e MSSQL_SA_PASSWORD='LocalDemo42!' \
  pockettsql --host 0.0.0.0 --port 1433 --memory --health-port 8080
```

## Performance vs. SQL Server 2022 in Docker

Measured head-to-head on the **same Linux x86_64 VM** (GCP `n2-standard-8`, 8 vCPU Intel Xeon @ 2.80 GHz, 31 GiB RAM, `pd-ssd`, Ubuntu 24.04.5 LTS) using the same official Microsoft driver (`go-mssqldb v1.8.0`), **1,000,000 rows + secondary index**, **`10s` warmup + `3 × 60s` repeated runs** per workload, strict per-commit `fsync` (`--synchronous full`) on PocketTSQL vs. `mcr.microsoft.com/mssql/server:2022-latest` with `--network=host` (zero Docker NAT overhead):

| Metric / Workload (1M rows, median of 3 × 60s runs) | PocketTSQL (`WAL full`, strict fsync) | SQL Server 2022 (`--network=host`) | Comparison |
| --- | ---: | ---: | ---: |
| **Artifact size** | **24.0 MiB** native binary | **2.2 GB** Docker image | **92x smaller** |
| **Cold start to first `SELECT 1`** | **104 ms** | **4,402 ms** (4.4 s) | **42x faster** |
| **Idle / post-1M-64-conn heap RAM** | **13.0 MiB** idle (`27.2 MiB` `VmRSS`) / **72–203 MiB** `RssAnon` | **845.9 MiB** / **4.77 GiB** container RAM | **24–65x less RAM** |
| **1M-row + secondary index seed** | **20.00 s** | **83.16 s** | **4.2x faster** |
| **64-conn 80/20 Mixed OLTP** *(~11.6M ops)* | **64,164 QPS** (p50 `226 µs`, p99 `4.99 ms`, p99.9 `6.22 ms`) | **30,570 QPS** (p50 `1.44 ms`, p99 `8.05 ms`, p99.9 `20.25 ms`) | **2.1x QPS, 3.3x lower p99.9** |
| **64-conn Point `SELECT`** *(~26.6M ops)* | **148,104 QPS** (p50 `199 µs`, p99 `3.38 ms`, p99.9 `5.13 ms`) | **37,644 QPS** (p50 `1.63 ms`, p99 `3.41 ms`, p99.9 `6.40 ms`) | **3.9x QPS, 8.2x lower p50** |
| **16-conn Index Range `SELECT` (10 rows)** *(~17.9M ops)* | **99,309 QPS** (p50 `111 µs`, p99 `892 µs`, p99.9 `2.33 ms`) | **24,098 QPS** (p50 `628 µs`, p99 `1.36 ms`, p99.9 `2.45 ms`) | **4.1x QPS, 5.7x lower p50** |
| **64-conn Concurrent `UPDATE` (100% writes)** *(~3.25M ops)* | **18,432 QPS** (p50 `3.42 ms`, p99 `4.24 ms`, p99.9 `21.44 ms`) | **13,686 QPS** (p50 `3.38 ms`, p99 `33.53 ms`, p99.9 `83.57 ms`) | **1.35x QPS, 7.9x lower p99** |
| **1M-row Full-Table `GROUP BY`** *(5 runs median)* | **26.68 ms** (`min 24.81 ms`, `max 39.70 ms`) | **28.14 ms** (`min 27.37 ms`, `max 229.87 ms`) | **1.05x faster median, 5.8x faster max** |

PocketTSQL leads SQL Server 2022 across **every measured axis** on the 1M-row sustained suite: **42x** faster cold start, **24–28x** less heap RAM, **4.2x** faster bulk load, **3.9x–4.1x** higher point/range read throughput, **2.1x** higher 80/20 mixed OLTP throughput, **1.35x** higher 100% write throughput with **7.9x** tighter p99 latency (with strict per-commit `fsync`), and faster 1M-row full-table `GROUP BY` via a WAL-consistent parallel B-tree leaf scanner (`~9.3 ms` on a compact WAL, `26.7 ms` even immediately after 3.25M sustained updates). See the [performance guide](docs/performance.md) for full run-by-run min–max variance, p50/p95/p99/p99.9 tables, macOS Apple Silicon results, internal Rust zero-allocation benchmarks, and exact reproduction commands using [`tests/go-compat/cmd/bench/main.go`](tests/go-compat/cmd/bench/main.go).

## Compatibility

PocketTSQL speaks TDS 7.4 and 8.0, the wire protocol used by SQL Server clients. The repository includes client tests for [.NET](tests/dotnet-compat), [Node.js](tests/node-compat), and [Go](tests/go-compat).

- **T-SQL** includes stored procedures, triggers, table-valued parameters, window functions, and JSON and XML queries.
- **Version profiles** select SQL Server behavior with `--sql-version`. Choose `2016`, `2017`, `2019`, `2022`, `2025`, or `azure`. Each database also has a compatibility level.
- **Storage** uses SQLite B-trees. Queries, locking, and performance can differ from SQL Server. Columnstore and memory-optimized table declarations do not provide SQL Server’s native storage engines.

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

- [Architecture](ARCHITECTURE.md) covers the path from a TDS request to SQLite storage.
- [Testing](docs/testing.md) lists the Rust, driver, SQL Server, and Babelfish test commands.
- [Development notes](docs/development-notes.md) collect the crate guide and detailed feature history.

## License

PocketTSQL is available under the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at your option.

The [Babelfish test fixtures](tests/babelfish-suite/manifest.json) come from [babelfish_extensions](https://github.com/babelfish-for-postgresql/babelfish_extensions). Their [upstream licenses and notices](tests/babelfish-suite/upstream) are included separately.
