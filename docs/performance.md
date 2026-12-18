# Performance & Resource Characteristics

PocketTSQL is built for low-overhead, high-throughput OLTP and fast feedback loops—especially compared to running Microsoft SQL Server inside Docker for local development, CI/CD, edge deployments, or database-per-tenant workloads.

## Head-to-Head Benchmark: PocketTSQL vs. SQL Server in Docker

Both targets were measured back-to-back on the **same machine**, using the **same official Microsoft Go driver (`github.com/microsoft/go-mssqldb v1.8.0`)** and the **exact same benchmark harness** ([`tests/go-compat/cmd/bench/main.go`](../tests/go-compat/cmd/bench/main.go)).

### Test Environment

| Component | Exact Version / Spec |
| --- | --- |
| **Hardware** | Apple M3 Pro (11 cores), 36 GB unified memory |
| **OS** | macOS 27.2.1 (Build `26B131`, arm64) |
| **PocketTSQL** | Release build (`rustc 1.94.1`), disk-backed WAL (`--data-dir`, default `--synchronous normal`) |
| **SQL Server (Docker)** | `mcr.microsoft.com/azure-sql-edge:latest` (native ARM64 SQL Server engine, no Rosetta emulation), Docker `29.8.2` |
| **Client Driver** | Go `1.27.5` + `github.com/microsoft/go-mssqldb v1.8.0`, `encrypt=disable`, localhost TCP |
| **Dataset & Warmup** | `dbo.bench_items (id INT PRIMARY KEY, name NVARCHAR(100), val INT)` seeded with 1,000 rows + 200-query warmup before timing |

### Footprint & Startup

| Metric | PocketTSQL (`--data-dir`) | Azure SQL Edge (Docker ARM64) | Ratio |
| --- | ---: | ---: | ---: |
| **Distribution size** | **19.4 MiB** (20,335,312 B binary) | **2.52 GB** (container image) | **133x smaller** |
| **Cold start to first `SELECT 1`** | **26.7 ms** | **11,320.2 ms** (11.3 s) | **424x faster** |
| **Idle memory** | **22.4 MiB** RSS (`22,896 KB`) | **398.7 MiB** container RAM | **17.8x less RAM** |
| **Post-load memory** (after 64-conn run) | **84.5 MiB** RSS (`86,480 KB`) | **463.1 MiB** container RAM | **5.5x less RAM** |

### Query Throughput & Latency (Identical `go-mssqldb` Client)

| Workload | PocketTSQL QPS (p50 / p99) | Azure SQL Edge QPS (p50 / p99) | Throughput Ratio |
| --- | ---: | ---: | ---: |
| **1-conn Point `SELECT` (ad-hoc)** (2,000 ops) | **16,620** (`60 µs` / `95 µs`) | **2,435** (`325 µs` / `2.13 ms`) | **6.8x** |
| **1-conn Point `SELECT` (`sp_executesql`)** (2,000 ops) | **15,990** (`59 µs` / `147 µs`) | **4,872** (`201 µs` / `376 µs`) | **3.3x** |
| **1-conn `INSERT` (autocommit)** (1,000 ops) | **5,723** (`171 µs` / `247 µs`) | **669** (`1.35 ms` / `4.23 ms`) | **8.6x** |
| **16-conn Concurrent `SELECT`** (10,000 ops) | **59,463** (`204 µs` / `565 µs`) | **22,043** (`631 µs` / `2.05 ms`) | **2.7x** |
| **64-conn Concurrent `SELECT`** (10,000 ops) | **41,338** (`774 µs` / `16.93 ms`) | **9,785** (`1.44 ms` / `7.23 ms`) | **4.2x** |
| **16-conn Concurrent `UPDATE`** (4,000 ops, disjoint rows) | **15,454** (`198 µs` / `19.22 ms`) | **2,674** (`5.06 ms` / `26.22 ms`) | **5.8x** |
| **64-conn Concurrent `UPDATE`** (4,000 ops, disjoint rows) | **10,718** (`366 µs` / `65.10 ms`) | **6,562** (`7.40 ms` / `43.41 ms`) | **1.6x** |
| **1-conn `GROUP BY` Aggregate** (500 ops, 2,000 rows) | **2,603** (`373 µs` / `495 µs`) | **1,168** (`812 µs` / `1.62 ms`) | **2.2x** |

> **Methodology & durability note:** PocketTSQL runs with SQLite WAL and its default `--synchronous normal` (durable against process crashes; use `--synchronous full` for strict power-loss fsync parity with SQL Server's transaction log flush). On macOS, Docker containers run inside a Linux VM with virtualized loopback networking, which adds overhead to Azure SQL Edge—this reflects the real developer experience on macOS, while Linux bare-metal Docker will narrow the gap. Also note the tail-latency trade-off at 64 concurrent connections: PocketTSQL achieves higher total QPS and lower p50, while Azure SQL Edge shows tighter p99 (`7.23 ms` vs `16.93 ms` on 64-conn `SELECT`, `43.41 ms` vs `65.10 ms` on 64-conn `UPDATE`) and scales upward from 16 to 64 concurrent writers.

## Internal Rust Engine & Zero-Allocation Benchmarks

In addition to the Go driver benchmark above, PocketTSQL's built-in Rust release suite ([`crates/pockettsql-server/tests/perf_zero_alloc_test.rs`](../crates/pockettsql-server/tests/perf_zero_alloc_test.rs)) measures the server and embedded engine directly without Go driver overhead (same Apple M3 Pro, 36 GB RAM, macOS 27.2.1, `rustc 1.94.1`):

| Benchmark | Measured Result | Notes |
| --- | --- | --- |
| **Steady-state TDS `SELECT` & `sp_executesql`** (2,000 queries) | **`alloc_count = 0`, `alloc_bytes = 0`** | Zero heap allocations on compiled read path |
| **64-connection RSS stability** (32,000 queries) | **+2.5 MiB RSS delta** | Flat memory under concurrency (`< 12 MiB` CI gate) |
| **1-thread in-process `SELECT`** | **2.21M QPS** | `232%` of raw SQLite autocommit |
| **8-thread concurrent `SELECT`** | **10.51M QPS** | `80.3%` of raw SQLite snapshot ceiling |
| **64-connection Pure-OLTP TCP `SELECT`** | **128k–137k QPS** | `77–84%` of raw TCP echo ceiling |
| **64-connection TLS (`Encrypt=Require`) `SELECT`** | **136.6k QPS** | Full TLS 1.3 + MS-TDS framing |
| **64-connection concurrent `UPDATE`** | **44.1k QPS** | Natural Group Commit over SQLite WAL |

## Why PocketTSQL Is Fast on OLTP

1. **Zero-allocation compiled fast path**: Parameterized `sp_executesql` RPCs and simple ad-hoc `SELECT`/`INSERT`/`UPDATE`/`DELETE` queries hit a shared compiled plan cache and stream TDS `ROW` tokens directly from SQLite `sqlite3_stmt` cells into reusable buffers.
2. **Inline Natural Group Commit**: Concurrent writers on the same database coalesce into batched SQLite WAL commits on a dedicated shard writer without per-query lock thrashing.
3. **Epoch-gated WAL reads & mmap**: Read paths leverage SQLite WAL shared snapshots with minimal contention across threads.

## Where SQL Server Still Wins (Honest Trade-offs)

PocketTSQL is **not** a drop-in replacement for every SQL Server workload. SQL Server's native storage engine remains stronger for:

- **High single-database write concurrency**: SQLite WAL serializes commits per database file. As shown in the 16→64 writer table above, Azure SQL Edge scales upward with more writers and maintains tighter p99 tail latency under heavy write contention, whereas PocketTSQL scales best across multiple databases (database-per-tenant).
- **Large analytical / warehouse scans**: SQL Server's native Columnstore indexes, batch-mode execution, and multi-gigabyte buffer pools outperform row-oriented SQLite B-trees on multi-million-row aggregations.
- **Native enterprise features**: CLR assemblies, Windows SSPI/Kerberos authentication, and Always On Availability Groups.

## Reproduce Locally

### 1. Head-to-head benchmark vs. SQL Server in Docker

```console
# Build release server and Go benchmark harness
CARGO_INCREMENTAL=0 cargo build --release --bin pockettsql-server
(cd tests/go-compat && go build -o /tmp/pockettsql-bench ./cmd/bench)

# Run against PocketTSQL (disk-backed WAL)
mkdir -p /tmp/pockettsql-bench-data
./target/release/pockettsql-server --data-dir /tmp/pockettsql-bench-data \
  --host 127.0.0.1 --port 14398 --sa-password 'BenchPass123!' &
SRV_PID=$!
/tmp/pockettsql-bench --wait-ready --port 14398 --password 'BenchPass123!'
/tmp/pockettsql-bench --port 14398 --password 'BenchPass123!' --label "PocketTSQL (disk WAL)"
kill $SRV_PID && rm -rf /tmp/pockettsql-bench-data

# Run against Azure SQL Edge in Docker (or mcr.microsoft.com/mssql/server:2022-latest on x86_64)
docker run -d --name pockettsql-bench-sql -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD='BenchPass123!' \
  -p 127.0.0.1:14399:1433 mcr.microsoft.com/azure-sql-edge:latest
/tmp/pockettsql-bench --wait-ready --port 14399 --password 'BenchPass123!' --timeout 120
/tmp/pockettsql-bench --port 14399 --password 'BenchPass123!' --label "Azure SQL Edge (Docker)"
docker rm -f pockettsql-bench-sql
```

### 2. Internal Rust zero-allocation & throughput suite

```console
CARGO_INCREMENTAL=0 cargo test --release -p pockettsql-server \
  --test perf_zero_alloc_test -- --test-threads=1 --nocapture
```
