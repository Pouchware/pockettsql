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

Measured head-to-head on **Linux x86_64** (GCP `n2-standard-8` Spot VM, 8 vCPU Intel Xeon @ 2.80 GHz, 31 GiB RAM, `pd-ssd`, Ubuntu 24.04.5 LTS) using the same official Microsoft driver (`go-mssqldb v1.8.0`) against PocketTSQL (release, disk-backed WAL `--data-dir`) and `mcr.microsoft.com/mssql/server:2022-latest` with `--network=host` (zero Docker NAT overhead):

| Metric / Workload | PocketTSQL (`WAL normal`) | PocketTSQL (`WAL full`) | SQL Server 2022 (`--network=host`) |
| --- | ---: | ---: | ---: |
| **Artifact size** | **23.8 MiB** binary | **23.8 MiB** binary | **2.2 GB** Docker image |
| **Cold start to first `SELECT 1`** | **159.6 ms** | **160.7 ms** | **6,194.6 ms** (6.2 s) |
| **Idle / post-load memory** | **25.3 MiB** / **275.6 MiB** RSS | **25.5 MiB** / **275.5 MiB** RSS | **846.5 MiB** / **904.1 MiB** |
| **1-conn Point `SELECT` (ad-hoc)** | **5,974 QPS** (p50 `159 µs`) | **6,147 QPS** (p50 `157 µs`) | **2,761 QPS** (p50 `363 µs`) |
| **1-conn Point `SELECT` (`sp_executesql`)** | **5,199 QPS** (p50 `193 µs`) | **5,583 QPS** (p50 `185 µs`) | **3,135 QPS** (p50 `300 µs`) |
| **1-conn `INSERT` (autocommit)** | **1,476 QPS** (p50 `638 µs`) | **431 QPS** (p50 `2.28 ms`) | **449 QPS** (p50 `2.18 ms`) |
| **16-conn Concurrent `SELECT`** | **26,653 QPS** (p50 `383 µs`) | **24,319 QPS** (p50 `406 µs`) | **18,429 QPS** (p50 `794 µs`) |
| **64-conn Concurrent `SELECT`** | **18,512 QPS** (p50 `1.30 ms`) | **18,798 QPS** (p50 `1.24 ms`) | **19,288 QPS** (p50 `2.84 ms`) |
| **16-conn Concurrent `UPDATE`** | **3,430 QPS** (p50 `3.50 ms`) | **612 QPS** (p50 `3.21 ms`) | **5,592 QPS** (p50 `2.78 ms`) |
| **64-conn Concurrent `UPDATE`** | **3,286 QPS** (p50 `16.96 ms`) | **633 QPS** (p50 `10.35 ms`) | **10,522 QPS** (p50 `5.54 ms`) |

PocketTSQL wins on startup (**39x**), footprint (**92x** smaller, **33x** less idle RAM), and 1–16 connection point reads (**1.4x–2.2x**). SQL Server 2022 wins on high-concurrency single-database writes (`16–64` concurrent `UPDATE`s) and tighter 64-connection p99 tail latency. See the [performance guide](docs/performance.md) for full p50/p99 latency numbers, macOS Apple Silicon native vs. Docker results, internal Rust zero-allocation benchmarks, and reproduction commands using [`tests/go-compat/cmd/bench/main.go`](tests/go-compat/cmd/bench/main.go).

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

Dual-licensed under MIT or Apache-2.0, at your option.
