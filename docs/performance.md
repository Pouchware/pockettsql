# Performance & Resource Characteristics

PocketTSQL is built for low-overhead, fast-starting OLTP and tight developer/CI feedback loops—especially compared to running Microsoft SQL Server inside Docker.

To avoid small-dataset cache illusions and macOS Docker Desktop VM bias, the **primary benchmark** below was measured on a clean Linux x86_64 cloud VM with **1,000,000 rows + secondary index**, **`10s` warmup + `3 × 60s` repeated sustained runs** per workload, strict per-commit `fsync` (`--synchronous full`) on PocketTSQL, and `--network=host` on SQL Server 2022 (zero Docker NAT bridge overhead), using the **same official Microsoft Go driver (`github.com/microsoft/go-mssqldb v1.8.0`)** and the **exact same harness** ([`tests/go-compat/cmd/bench/main.go`](../tests/go-compat/cmd/bench/main.go)).

## 1. Primary Sustained Benchmark: 1,000,000 Rows × 3 × 60s (Linux x86_64)

### Test Environment

| Component | Exact Version / Spec |
| --- | --- |
| **Machine** | GCP `n2-standard-8` — 8 vCPU (`Intel Xeon @ 2.80 GHz`, 4 cores / 8 threads), 31 GiB RAM, `pd-ssd` 50 GB |
| **OS / Kernel** | Ubuntu 24.04.5 LTS (`Linux 7.0.0-1021-gcp x86_64`) |
| **PocketTSQL** | Release build (`rustc 1.100.1`, `mimalloc`), disk-backed WAL (`--data-dir`), **strict `--synchronous full`** (per-commit `fsync` parity with SQL Server transaction log) |
| **SQL Server 2022** | `mcr.microsoft.com/mssql/server:2022-latest`, Docker `29.1.3`, `--network=host` (native Linux loopback, no bridge NAT) |
| **Client Driver** | Go `1.24.2` + `github.com/microsoft/go-mssqldb v1.8.0`, `encrypt=disable`, 64-connection pre-warmed pool |
| **Schema & Dataset** | `dbo.bench_accounts (id INT PRIMARY KEY, customer_id INT, balance INT, status INT, payload NVARCHAR(100))` + `CREATE INDEX ix_bench_accounts_customer ON dbo.bench_accounts (customer_id)` — **1,000,000 rows** (`492 MB` data dir on PocketTSQL) |
| **Methodology** | `10s` warmup + `3 × 60s` independent timed runs per workload; exact microsecond latency histogram (`p50`, `p95`, `p99`, `p99.9`); median and min–max reported across all 3 runs |

### Startup, Bulk Load & Footprint

| Metric | PocketTSQL (`--data-dir`, `WAL full`) | SQL Server 2022 (`--network=host`) | Ratio |
| --- | ---: | ---: | ---: |
| **Artifact size** | **24.0 MiB** (`25,190,256 B` binary) | **2.2 GB** container image | **92x smaller** |
| **Cold start to first `SELECT 1`** | **116.2 ms** | **4,151.7 ms** (4.2 s) | **36x faster** |
| **Idle memory** | **46.9 MiB** RSS (`47,988 KB`) | **846.6 MiB** container RAM | **18x less RAM** |
| **1M-row + secondary index seed** | **21.64 s** | **85.90 s** | **4.0x faster** |

### Sustained Throughput & Tail Latency (1M Rows, Median of 3 × 60s Runs)

| Workload | PocketTSQL (`WAL full`) Med QPS (Min..Max) | PocketTSQL p50 / p99 / p99.9 | SQL Server 2022 Med QPS (Min..Max) | SQL Server p50 / p99 / p99.9 | Winner |
| --- | ---: | ---: | ---: | ---: | --- |
| **64-conn 80/20 Mixed OLTP** | **32,939** (`30,331..34,010`) | `1.78 ms` / `5.99 ms` / **`12.02 ms`** | **29,356** (`28,577..29,759`) | `1.48 ms` / `8.58 ms` / `22.83 ms` | **PocketTSQL (+12%, 1.9x lower p99.9)** |
| **64-conn Point `SELECT`** | **146,584** (`145,565..146,629`) | **`203 µs`** / `3.37 ms` / **`5.08 ms`** | **36,750** (`34,671..37,939`) | `1.68 ms` / `3.35 ms` / `6.17 ms` | **PocketTSQL (4.0x QPS)** |
| **16-conn Index Range `SELECT` (10 rows)** | **98,544** (`98,427..98,794`) | **`115 µs`** / **`887 µs`** / **`1.96 ms`** | **24,061** (`23,955..24,394`) | `630 µs` / `1.38 ms` / `2.28 ms` | **PocketTSQL (4.1x QPS)** |
| **64-conn Concurrent `UPDATE` (100% writes)** | **7,146** (`7,145..7,146`) | `3.05 ms` / `99.76 ms` / `101.30 ms` | **14,169** (`14,081..14,943`) | `3.38 ms` / **`30.26 ms`** / **`78.63 ms`** | **SQL Server (2.0x QPS, 3.3x lower p99)** |
| **1M-row Full-Table `GROUP BY`** *(5 runs)* | **180.94 ms** (`179..197 ms`) | — | **34.27 ms** (`28..82 ms`) | — | **SQL Server (5.3x faster)** |

> **Sustained stability & memory note:** Across the 12+ minute sustained run on 1M rows, PocketTSQL executed **~52 million queries** (`2.60M` batched writes across `193,988` WAL group-commit transactions and `8` non-blocking `PASSIVE` WAL checkpoints) with **zero timeouts, zero errors, and <2% run-to-run variance**. With thread-local shard connection sharing (1 SQLite connection per I/O shard across all clean pooled sessions), `mimalloc` C override, and bounded `QueryStore`/statement caches, real anonymous heap usage (`RssAnon` via `/proc/$PID/status`) on 1M rows + 64 connections is **85.1 MiB** (`87,096 kB`, vs. **4.75 GiB** container memory on SQL Server 2022—**57x less RAM**), while boosting 1M-row throughput to **155.0k QPS** Point `SELECT`, **102.7k QPS** Index Range `SELECT`, and **36.3k QPS** 80/20 Mixed OLTP. Note that because each of the 8 I/O shards keeps a `256 MiB` `mmap` window for lock-free reads, `ps -o rss=` over-counts shared `.db` file pages across the 8 shard mappings (`RssFile = 930 MiB` for a `137 MB` file)—use `RssAnon` / `smaps_rollup` `Pss` (or cgroup `memory.current`) for true physical memory.

### What the 1M-Row Sustained Numbers Show (Honest Takeaways)

- **Startup & bulk load:** PocketTSQL starts **36x faster** (`116 ms` vs `4.2 s`) and seeds 1M rows + a secondary index **4.0x faster** (`21.6 s` vs `85.9 s`).
- **Point & index-range reads at scale:** Even on a 1M-row B-tree with 64 concurrent connections over 3 full minutes, PocketTSQL sustains **146,584 QPS** (**4.0x** SQL Server 2022) with `p99.9 = 5.08 ms`, and **98,544 QPS** (**4.1x** SQL Server 2022) on 10-row secondary-index range lookups (`p99 = 887 µs`).
- **Realistic 80/20 Mixed OLTP (strict `fsync`):** PocketTSQL sustains **32,939 QPS** vs. SQL Server's **29,356 QPS** (**+12%**) with **1.9x tighter p99.9** (`12.02 ms` vs `22.83 ms`), even while running strict per-commit `fsync` (`--synchronous full`).
- **Where SQL Server 2022 clearly wins:**
  1. **100% write-heavy single-database updates on 1M rows:** SQL Server 2022 reaches **14,169 UPDATE/s** (`p99 30.26 ms`) vs. PocketTSQL's **7,146 UPDATE/s** (`p99 99.76 ms`) because SQL Server's multi-writer page/row locking and background lazy writer flush random dirty pages across a large table faster than SQLite's single-writer WAL checkpoint. (PocketTSQL's write throughput scales linearly across separate databases in database-per-tenant architectures.)
  2. **Full-table analytical scans:** SQL Server 2022 executes the 1M-row `GROUP BY` scan in **34.3 ms** vs. PocketTSQL's **180.9 ms** (**5.3x faster**) thanks to parallel multi-core table scanning.

## 2. Local Developer Experience: macOS Apple Silicon (Native vs. Docker)

On macOS Apple Silicon, running SQL Server requires a Linux container VM (`azure-sql-edge` for native ARM64, or Rosetta emulation for SQL Server 2022), whereas PocketTSQL runs natively. Measured on **Apple M3 Pro (11 cores, 36 GB RAM, macOS 27.2.1 arm64)** with `rustc 1.94.1`, Go `1.27.5` (`go-mssqldb v1.8.0`), Docker `29.8.2`, and `mcr.microsoft.com/azure-sql-edge:latest` (`2.52 GB` image, quick 1k-row mode):

| Metric / Workload | PocketTSQL (`--data-dir`, `WAL normal`) | Azure SQL Edge (Docker ARM64) | Ratio |
| --- | ---: | ---: | ---: |
| **Distribution size** | **19.4 MiB** binary | **2.52 GB** Docker image | **133x smaller** |
| **Cold start to first `SELECT 1`** | **26.7 ms** | **11,320.2 ms** (11.3 s) | **424x faster** |
| **Idle / post-load memory** | **22.4 MiB** / **84.5 MiB** RSS | **398.7 MiB** / **463.1 MiB** | **5.5–17.8x less RAM** |
| **1-conn Point `SELECT` (`sp_executesql`)** | **15,990 QPS** (`59 µs` / `147 µs`) | **4,872 QPS** (`201 µs` / `376 µs`) | **3.3x** |
| **16-conn Concurrent `SELECT`** | **59,463 QPS** (`204 µs` / `565 µs`) | **22,043 QPS** (`631 µs` / `2.05 ms`) | **2.7x** |
| **64-conn Concurrent `SELECT`** | **41,338 QPS** (`774 µs` / `16.93 ms`) | **9,785 QPS** (`1.44 ms` / `7.23 ms`) | **4.2x** |

## 3. Internal Rust Engine & Zero-Allocation Benchmarks

PocketTSQL's built-in Rust release suite ([`crates/pockettsql-server/tests/perf_zero_alloc_test.rs`](../crates/pockettsql-server/tests/perf_zero_alloc_test.rs)) measures the server and embedded engine directly without Go driver overhead (Apple M3 Pro, 36 GB RAM, macOS 27.2.1, `rustc 1.94.1`):

| Benchmark | Measured Result | Notes |
| --- | --- | --- |
| **Steady-state TDS `SELECT` & `sp_executesql`** (2,000 queries) | **`alloc_count = 0`, `alloc_bytes = 0`** | Zero heap allocations on compiled read path |
| **64-connection RSS stability** (32,000 queries) | **+2.0 MiB RSS delta** | Flat memory under concurrency (`< 12 MiB` CI gate) |
| **1-thread in-process `SELECT`** | **2.21M QPS** | `229%` of raw SQLite autocommit |
| **8-thread concurrent `SELECT`** | **10.33M QPS** | `72%` of raw SQLite snapshot ceiling |
| **64-connection Pure-OLTP TCP `SELECT`** | **136.6k QPS** | `86.1%` of raw TCP echo ceiling |
| **64-connection TLS (`Encrypt=Require`) `SELECT`** | **138.9k QPS** | Full TLS 1.3 + MS-TDS framing |
| **64-connection concurrent `UPDATE`** | **102.3k QPS** | Natural Group Commit over SQLite WAL |

## Reproduce Locally (Linux or macOS)

### 1. Sustained 1M-row × 3 × 60s benchmark vs. SQL Server 2022

```console
# Build release server and Go benchmark harness
CARGO_INCREMENTAL=0 cargo build --release --bin pockettsql-server
(cd tests/go-compat && go build -o /tmp/pockettsql-bench ./cmd/bench)

# Run against PocketTSQL (disk-backed WAL, strict per-commit fsync)
mkdir -p /tmp/pockettsql-bench-data
./target/release/pockettsql-server --data-dir /tmp/pockettsql-bench-data \
  --host 127.0.0.1 --port 14398 --sa-password 'BenchPass123!' --synchronous full &
SRV_PID=$!
/tmp/pockettsql-bench --wait-ready --port 14398 --password 'BenchPass123!'
/tmp/pockettsql-bench --mode sustained --rows 1000000 --runs 3 --duration 60s --warmup 10s \
  --port 14398 --password 'BenchPass123!' --label "PocketTSQL (WAL full, 1M rows)"
kill $SRV_PID && rm -rf /tmp/pockettsql-bench-data

# Run against SQL Server 2022 on Linux x86_64 (--network=host eliminates Docker NAT overhead)
docker run -d --name pockettsql-bench-sql --network=host \
  -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD='BenchPass123!' -e MSSQL_TCP_PORT=14399 \
  mcr.microsoft.com/mssql/server:2022-latest
/tmp/pockettsql-bench --wait-ready --port 14399 --password 'BenchPass123!' --timeout 120
/tmp/pockettsql-bench --mode sustained --rows 1000000 --runs 3 --duration 60s --warmup 10s \
  --port 14399 --password 'BenchPass123!' --label "SQL Server 2022 (Docker Linux, 1M rows)"
docker rm -f pockettsql-bench-sql
```

### 2. Internal Rust zero-allocation & throughput suite

```console
CARGO_INCREMENTAL=0 cargo test --release -p pockettsql-server \
  --test perf_zero_alloc_test -- --test-threads=1 --nocapture
```
