# Performance & Resource Characteristics

PocketTSQL is built for low-overhead, fast-starting OLTP and tight developer/CI feedback loops—especially compared to running Microsoft SQL Server inside Docker.

To avoid macOS Docker Desktop VM bias, the **primary head-to-head benchmark** below was measured on a clean Linux x86_64 cloud VM with `--network=host` for SQL Server 2022 (zero Docker NAT bridge overhead), using the **same official Microsoft Go driver (`github.com/microsoft/go-mssqldb v1.8.0`)** and the **exact same harness** ([`tests/go-compat/cmd/bench/main.go`](../tests/go-compat/cmd/bench/main.go)).

## 1. Primary Benchmark: Linux x86_64 (PocketTSQL vs. SQL Server 2022 Docker)

### Test Environment

| Component | Exact Version / Spec |
| --- | --- |
| **Machine** | GCP `n2-standard-8` Spot VM — 8 vCPU (`Intel Xeon @ 2.80 GHz`, 4 cores / 8 threads), 31 GiB RAM, `pd-ssd` 50 GB |
| **OS / Kernel** | Ubuntu 24.04.5 LTS (`Linux 7.0.0-1021-gcp x86_64`) |
| **PocketTSQL** | Release build (`rustc 1.100.1`), disk-backed WAL (`--data-dir`), measured with both `--synchronous normal` (default) and `--synchronous full` (per-commit fsync) |
| **SQL Server 2022** | `mcr.microsoft.com/mssql/server:2022-latest`, Docker `29.1.3`, `--network=host` (native Linux loopback, no bridge NAT) |
| **Client Driver** | Go `1.24.2` + `github.com/microsoft/go-mssqldb v1.8.0`, `encrypt=disable`, localhost TCP |
| **Dataset & Warmup** | `dbo.bench_items (id INT PRIMARY KEY, name NVARCHAR(100), val INT)` seeded with 1,000 rows + 200-query warmup + 64 pre-warmed pooled connections |

### Footprint & Cold Start

| Metric | PocketTSQL (`--data-dir`, `mimalloc`) | SQL Server 2022 (Docker Linux) | Ratio |
| --- | ---: | ---: | ---: |
| **Artifact size** | **24.0 MiB** (`25,190,256 B` binary) | **2.2 GB** container image | **92x smaller** |
| **Cold start to first `SELECT 1`** | **160.0–171.5 ms** | **5,334.8 ms** (5.3 s) | **31–33x faster** |
| **Idle memory** | **46.7 MiB** RSS (`47,804 KB`) | **847.5 MiB** container RAM | **18x less RAM** |
| **Post-load memory** (after 64-conn run) | **223.0 MiB** RSS (`228,336 KB`) | **906.5 MiB** container RAM | **4.1x less RAM** |

### Query Throughput & Latency (Identical `go-mssqldb` Client)

| Workload | PocketTSQL `WAL normal` QPS (p50 / p99) | PocketTSQL `WAL full` QPS (p50 / p99) | SQL Server 2022 (`--network=host`) QPS (p50 / p99) |
| --- | ---: | ---: | ---: |
| **1-conn Point `SELECT` (ad-hoc)** (2,000 ops) | **13,592** (`70 µs` / `158 µs`) | **12,273** (`78 µs` / `128 µs`) | **3,106** (`335 µs` / `470 µs`) |
| **1-conn Point `SELECT` (`sp_executesql`)** (2,000 ops) | **14,284** (`68 µs` / `139 µs`) | **14,075** (`68 µs` / `124 µs`) | **3,979** (`253 µs` / `407 µs`) |
| **1-conn `INSERT` (autocommit)** (1,000 ops) | **6,360** (`135 µs` / `289 µs`) | **643** (`1.52 ms` / `2.04 ms`) | **619** (`1.59 ms` / `2.31 ms`) |
| **16-conn Concurrent `SELECT`** (10,000 ops) | **86,164** (`129 µs` / `950 µs`) | **89,090** (`121 µs` / `1.01 ms`) | **22,749** (`657 µs` / `1.55 ms`) |
| **64-conn Concurrent `SELECT`** (10,000 ops) | **91,359** (`287 µs` / `4.26 ms`) | **98,014** (`258 µs` / `3.94 ms`) | **26,030** (`2.25 ms` / `6.88 ms`) |
| **16-conn Concurrent `UPDATE`** (4,000 ops, disjoint) | **54,654** (`238 µs` / `844 µs`) | **6,331** (`2.47 ms` / `3.64 ms`) | **6,443** (`2.42 ms` / `4.40 ms`) |
| **64-conn Concurrent `UPDATE`** (4,000 ops, disjoint) | **58,837** (`546 µs` / `14.76 ms`) | **22,770** (`2.67 ms` / `6.06 ms`) | **12,947** (`4.44 ms` / `11.66 ms`) |
| **1-conn `GROUP BY` Aggregate** (500 ops, 2k rows) | **1,399** (`710 µs` / `946 µs`) | **1,394** (`712 µs` / `866 µs`) | **802** (`1.43 ms` / `1.53 ms`) |

### What the Linux Numbers Show (Honest Takeaways)

- **Startup & footprint:** PocketTSQL starts **31–33x faster** (`160–172 ms` vs `5.3 s`), ships as a **92x smaller** binary (`24.0 MiB` vs `2.2 GB`), and stays at **223 MiB RSS** after a 64-connection burst (vs **907 MiB** for SQL Server 2022).
- **Point reads (1–64 conns):** PocketTSQL is **3.5x–4.4x faster** across every concurrency level, reaching **98,014 QPS** at 64 connections (vs `26,030 QPS` on SQL Server 2022) with **1.7x lower p99 latency** (`3.94 ms` vs `6.88 ms`).
- **Single-writer durability:** Under strict per-commit `fsync` (`--synchronous full`), PocketTSQL slightly edges out SQL Server 2022 (`643` vs `619 INSERT/s`, `1.52 ms` vs `1.59 ms` p50). Under default `--synchronous normal` (process-crash durable WAL), PocketTSQL reaches `6,360 INSERT/s` (**10.3x faster**).
- **Concurrent autocommit writes (16–64 writers):** Because `WriteCoordinator` coalesces concurrent writers asynchronously (`op.await`, zero worker-thread blocking) into batched WAL commits (`9,000` write ops in `1,626` commits under `WAL full`), PocketTSQL **matches SQL Server 2022 at 16 writers** (`6,331` vs `6,443 UPDATE/s`, tighter p99 `3.64 ms` vs `4.40 ms`) and **outperforms SQL Server 2022 by 1.8x at 64 writers** even under strict `fsync` (`22,770` vs `12,947 UPDATE/s`, p99 `6.06 ms` vs `11.66 ms`)—and **4.5x** under `WAL normal` (`58,837 UPDATE/s`).

## 2. Local Developer Experience: macOS Apple Silicon (Native vs. Docker)

On macOS Apple Silicon, running SQL Server requires a Linux container VM (and x86_64 emulation for SQL Server 2022, or native ARM64 `azure-sql-edge`), whereas PocketTSQL runs natively. Measured on **Apple M3 Pro (11 cores, 36 GB RAM, macOS 27.2.1 arm64)** with `rustc 1.94.1`, Go `1.27.5` (`go-mssqldb v1.8.0`), Docker `29.8.2`, and native ARM64 `mcr.microsoft.com/azure-sql-edge:latest` (`2.52 GB` image):

| Metric / Workload | PocketTSQL (`--data-dir`, `WAL normal`) | Azure SQL Edge (Docker ARM64) | Ratio |
| --- | ---: | ---: | ---: |
| **Distribution size** | **19.4 MiB** (`20,335,312 B` binary) | **2.52 GB** Docker image | **133x smaller** |
| **Cold start to first `SELECT 1`** | **26.7 ms** | **11,320.2 ms** (11.3 s) | **424x faster** |
| **Idle / post-load memory** | **22.4 MiB** / **84.5 MiB** RSS | **398.7 MiB** / **463.1 MiB** | **5.5–17.8x less RAM** |
| **1-conn Point `SELECT` (ad-hoc)** | **16,620 QPS** (`60 µs` / `95 µs`) | **2,435 QPS** (`325 µs` / `2.13 ms`) | **6.8x** |
| **1-conn Point `SELECT` (`sp_executesql`)** | **15,990 QPS** (`59 µs` / `147 µs`) | **4,872 QPS** (`201 µs` / `376 µs`) | **3.3x** |
| **1-conn `INSERT` (autocommit)** | **5,723 QPS** (`171 µs` / `247 µs`) | **669 QPS** (`1.35 ms` / `4.23 ms`) | **8.6x** |
| **16-conn Concurrent `SELECT`** | **59,463 QPS** (`204 µs` / `565 µs`) | **22,043 QPS** (`631 µs` / `2.05 ms`) | **2.7x** |
| **64-conn Concurrent `SELECT`** | **41,338 QPS** (`774 µs` / `16.93 ms`) | **9,785 QPS** (`1.44 ms` / `7.23 ms`) | **4.2x** |
| **16-conn Concurrent `UPDATE`** | **15,454 QPS** (`198 µs` / `19.22 ms`) | **2,674 QPS** (`5.06 ms` / `26.22 ms`) | **5.8x** |
| **64-conn Concurrent `UPDATE`** | **10,718 QPS** (`366 µs` / `65.10 ms`) | **6,562 QPS** (`7.40 ms` / `43.41 ms`) | **1.6x** |
| **1-conn `GROUP BY` Aggregate (2k rows)** | **2,603 QPS** (`373 µs` / `495 µs`) | **1,168 QPS** (`812 µs` / `1.62 ms`) | **2.2x** |

## 3. Internal Rust Engine & Zero-Allocation Benchmarks

PocketTSQL's built-in Rust release suite ([`crates/pockettsql-server/tests/perf_zero_alloc_test.rs`](../crates/pockettsql-server/tests/perf_zero_alloc_test.rs)) measures the server and embedded engine directly without Go driver overhead (Apple M3 Pro, 36 GB RAM, macOS 27.2.1, `rustc 1.94.1`):

| Benchmark | Measured Result | Notes |
| --- | --- | --- |
| **Steady-state TDS `SELECT` & `sp_executesql`** (2,000 queries) | **`alloc_count = 0`, `alloc_bytes = 0`** | Zero heap allocations on compiled read path |
| **64-connection RSS stability** (32,000 queries) | **+1.8 MiB RSS delta** | Flat memory under concurrency (`< 12 MiB` CI gate) |
| **1-thread in-process `SELECT`** | **2.23M QPS** | `230%` of raw SQLite autocommit |
| **8-thread concurrent `SELECT`** | **10.33M QPS** | `72.3%` of raw SQLite snapshot ceiling |
| **64-connection Pure-OLTP TCP `SELECT`** | **136.6k QPS** | `86.1%` of raw TCP echo ceiling |
| **64-connection TLS (`Encrypt=Require`) `SELECT`** | **138.9k QPS** | Full TLS 1.3 + MS-TDS framing |
| **64-connection concurrent `UPDATE`** | **102.3k QPS** | Natural Group Commit over SQLite WAL |

## Where SQL Server Still Wins

PocketTSQL is **not** a drop-in replacement for every SQL Server workload. SQL Server's native storage engine remains stronger for:

- **Long-running multi-writer explicit transactions:** While PocketTSQL's async Natural Group Commit scales autocommit OLTP writes beyond SQL Server 2022 (`22.8k` vs `12.9k UPDATE/s` at 64 writers under `fsync`), SQL Server's row/page-level locking remains stronger when dozens of long-running multi-statement `BEGIN TRAN ... COMMIT` transactions hold locks concurrently on the same database.
- **Large analytical / warehouse scans:** SQL Server's native Columnstore indexes, batch-mode execution, and multi-gigabyte buffer pools outperform row-oriented SQLite B-trees on multi-million-row aggregations.
- **Native enterprise features:** CLR assemblies, Windows SSPI/Kerberos authentication, and Always On Availability Groups.

## Reproduce Locally (Linux or macOS)

### 1. Head-to-head benchmark vs. SQL Server in Docker

```console
# Build release server and Go benchmark harness
CARGO_INCREMENTAL=0 cargo build --release --bin pockettsql-server
(cd tests/go-compat && go build -o /tmp/pockettsql-bench ./cmd/bench)

# Run against PocketTSQL (disk-backed WAL; add --synchronous full for strict per-commit fsync)
mkdir -p /tmp/pockettsql-bench-data
./target/release/pockettsql-server --data-dir /tmp/pockettsql-bench-data \
  --host 127.0.0.1 --port 14398 --sa-password 'BenchPass123!' &
SRV_PID=$!
/tmp/pockettsql-bench --wait-ready --port 14398 --password 'BenchPass123!'
/tmp/pockettsql-bench --port 14398 --password 'BenchPass123!' --label "PocketTSQL (WAL normal)"
kill $SRV_PID && rm -rf /tmp/pockettsql-bench-data

# Run against SQL Server 2022 on Linux x86_64 (--network=host eliminates Docker NAT overhead)
docker run -d --name pockettsql-bench-sql --network=host \
  -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD='BenchPass123!' -e MSSQL_TCP_PORT=14399 \
  mcr.microsoft.com/mssql/server:2022-latest
/tmp/pockettsql-bench --wait-ready --port 14399 --password 'BenchPass123!' --timeout 120
/tmp/pockettsql-bench --port 14399 --password 'BenchPass123!' --label "SQL Server 2022 (Docker Linux)"
docker rm -f pockettsql-bench-sql
```

### 2. Internal Rust zero-allocation & throughput suite

```console
CARGO_INCREMENTAL=0 cargo test --release -p pockettsql-server \
  --test perf_zero_alloc_test -- --test-threads=1 --nocapture
```
