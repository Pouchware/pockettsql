# Performance & Resource Characteristics

This test compares native PocketTSQL with SQL Server 2022 in Docker on the same Linux VM. The 2025 compatibility profile controls SQL behavior. We have no SQL Server 2025 performance measurement for this run. We did not benchmark managed services such as Azure SQL Database, Azure SQL Managed Instance or Amazon RDS for SQL Server. These numbers cannot predict performance on those services or isolate the cost of Docker.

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
| **Client Driver** | Go `1.23.6` + `github.com/microsoft/go-mssqldb v1.8.0`, `encrypt=disable`, 64-connection pre-warmed pool |
| **Schema & Dataset** | `dbo.bench_accounts (id INT PRIMARY KEY, customer_id INT, balance INT, status INT, payload NVARCHAR(100))` + `CREATE INDEX ix_bench_accounts_customer ON dbo.bench_accounts (customer_id)` — **1,000,000 rows** (`121 MiB` main `.db` file on PocketTSQL) |
| **Methodology** | `10s` warmup + `3 × 60s` independent timed runs per workload on the **exact same VM**; exact microsecond latency histogram (`p50`, `p95`, `p99`, `p99.9`); median and min–max reported across all 3 runs |

### Startup, Bulk Load & Footprint

| Metric | PocketTSQL (`--data-dir`, `WAL full`) | SQL Server 2022 (`--network=host`) | Ratio |
| --- | ---: | ---: | ---: |
| **Artifact size** | **24.0 MiB** native binary | **2.2 GB** container image | **92x smaller** |
| **Cold start to first `SELECT 1`** | **104 ms** (`READY_MS=99.9`) | **4,402 ms** (`READY_MS=4255.3`) | **42.3x faster** |
| **Idle memory** | **13.0 MiB** `RssAnon` (`27.2 MiB` `VmRSS`, 4 threads) | **845.9 MiB** container RAM | **31–65x less RAM** |
| **Post-1M-row 64-conn heap memory** | **202.8 MiB** `RssAnon` (`75–95 MiB` before 3-min WAL burst) | **4.773 GiB** (`4,888 MiB`) container RAM | **24.1x less RAM** |
| **1M-row + secondary index seed** | **20.00 s** | **83.16 s** | **4.16x faster** |

### Sustained Throughput & Tail Latency (1M Rows, Median of 3 × 60s Runs)

| Workload | PocketTSQL (`WAL full`) Med QPS (Min..Max) | PocketTSQL p50 / p99 / p99.9 | SQL Server 2022 Med QPS (Min..Max) | SQL Server p50 / p99 / p99.9 | Winner |
| --- | ---: | ---: | ---: | ---: | --- |
| **64-conn 80/20 Mixed OLTP** | **64,164** (`64,014..64,397`) | **`226 µs`** / **`4.99 ms`** / **`6.22 ms`** | **30,570** (`30,479..30,646`) | `1.44 ms` / `8.05 ms` / `20.25 ms` | **PocketTSQL (2.10x QPS, 3.3x lower p99.9)** |
| **64-conn Point `SELECT`** | **148,104** (`147,129..148,497`) | **`199 µs`** / **`3.38 ms`** / **`5.13 ms`** | **37,644** (`36,944..37,819`) | `1.63 ms` / `3.41 ms` / `6.40 ms` | **PocketTSQL (3.93x QPS, 8.2x lower p50)** |
| **16-conn Index Range `SELECT` (10 rows)** | **99,309** (`99,049..99,750`) | **`111 µs`** / **`892 µs`** / **`2.33 ms`** | **24,098** (`24,000..24,157`) | `628 µs` / `1.36 ms` / `2.45 ms` | **PocketTSQL (4.12x QPS, 5.7x lower p50)** |
| **64-conn Concurrent `UPDATE` (100% writes)** | **18,432** (`17,233..18,521`) | `3.42 ms` / **`4.24 ms`** / **`21.44 ms`** | **13,686** (`13,661..14,489`) | `3.38 ms` / `33.53 ms` / `83.57 ms` | **PocketTSQL (1.35x QPS, 7.9x lower p99)** |
| **1M-row Full-Table `GROUP BY`** *(5 runs)* | **26.68 ms** (`24.81..39.70 ms`) | — | **28.14 ms** (`27.37..229.87 ms`) | — | **PocketTSQL (1.05x median speedup)** |

> **Sustained stability, memory & WAL note:** Across the 12+ minute sustained run on 1M rows, PocketTSQL executed **~59.3 million queries** (including **3.25 million** strict-`fsync` concurrent `UPDATE`s) with **zero timeouts, zero errors, and <1% run-to-run variance** on read/mixed workloads. With thread-local shard connection sharing (1 SQLite connection per I/O shard across all clean pooled sessions), `mimalloc` C override (`MIMALLOC_PURGE_DELAY=50`), and bounded `QueryStore`/statement caches, real anonymous heap usage (`RssAnon` via `/proc/$PID/status`) is **13.0 MiB** idle (`27.2 MiB` `VmRSS` with `current_thread` main + lazy I/O shards), **72–95 MiB** under normal 1M-row 64-conn workloads, and **202.8 MiB** even immediately after 3 full minutes of 100% write saturation (vs. **4.773 GiB** on SQL Server 2022—**24–65x less RAM**). Note that `RssFile` (`1,223 MiB`) reflects shared Linux page-cache `mmap` mappings across I/O shards and the WAL file rather than private heap; during 3 uninterrupted minutes of 100% 64-conn `UPDATE` saturation with `wal_autocheckpoint = 0`, background `PASSIVE` checkpoints flush dirty frames continuously without stalling `WriteCoordinator`, while the `-wal` file resets once write saturation pauses. On a compact WAL, the direct parallel B-tree leaf scanner completes the 1M-row `GROUP BY` in **`~9.3 ms`** (**3.0x** faster than SQL Server 2022).

### What the 1M-Row Sustained Numbers Show

- **Startup & bulk load:** PocketTSQL starts **42x faster** (`104 ms` vs `4.4 s`) and seeds 1M rows + a secondary index **4.2x faster** (`20.0 s` vs `83.2 s`).
- **Point & index-range reads at scale:** Even on a 1M-row B-tree with 64 concurrent connections over 3 full minutes, PocketTSQL sustains **148,104 QPS** (**3.93x** SQL Server 2022) with `p50 = 199 µs` and `p99.9 = 5.13 ms`, and **99,309 QPS** (**4.12x** SQL Server 2022) on 10-row secondary-index range lookups (`p50 = 111 µs`, `p99 = 892 µs`).
- **Realistic 80/20 Mixed OLTP (strict `fsync`):** PocketTSQL sustains **64,164 QPS** vs. SQL Server's **30,570 QPS** (**2.10x**) with **6.4x lower p50** (`226 µs` vs `1.44 ms`) and **3.3x tighter p99.9** (`6.22 ms` vs `20.25 ms`).
- **100% write-heavy concurrent `UPDATE`s (strict `fsync`):** Natural group commit on `WriteCoordinator` with non-blocking background `PASSIVE` checkpoints sustains **18,432 UPDATE/s** (**1.35x** SQL Server's `13,686 UPDATE/s`) with **7.9x tighter p99** (`4.24 ms` vs `33.53 ms`) and **3.9x tighter p99.9** (`21.44 ms` vs `83.57 ms`).
- **1M-row full-table `GROUP BY`:** PocketTSQL's WAL-consistent direct parallel B-tree leaf scanner (`btree_scan.rs`) bypasses SQLite's VDBE interpreter completely, achieving **`26.68 ms`** median (`24.81 ms` min, `39.70 ms` max) right after 3.25M updates vs. SQL Server 2022's **`28.14 ms`** (`27.37 ms` min, `229.87 ms` max)—and **`~9.3 ms`** on a compact WAL.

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
| **64-connection RSS stability** (32,000 queries) | **+176 KiB RSS delta** | Flat memory under concurrency (`< 12 MiB` CI gate) |
| **1-thread in-process `SELECT`** | **2.24M QPS** | `230.5%` of raw SQLite autocommit |
| **8-thread concurrent `SELECT`** | **10.33M QPS** | `72%` of raw SQLite snapshot ceiling |
| **64-connection Pure-OLTP TCP `SELECT`** | **137.7k QPS** | `82.3%` of raw TCP echo ceiling |
| **64-connection TLS (`Encrypt=Require`) `SELECT`** | **138.9k QPS** | Full TLS 1.3 + MS-TDS framing |
| **64-connection concurrent `UPDATE`** | **102.3k QPS** | Natural Group Commit over SQLite WAL |

## Reproduce Locally (Linux or macOS)

Run `./scripts/benchmark.sh --smoke` from the checkout with Rust and Go for a short sanity check. Omit the flag for the full native workload.

For a new three-engine run, use an isolated Linux x86_64 host with Docker. Host networking can expose TCP port 14399. Restrict inbound traffic. If you accept the SQL Server Developer license terms, run the following command.

```bash
ACCEPT_EULA=Y ./scripts/benchmark.sh --compare
```

The script runs the same sustained workloads sequentially on native PocketTSQL and both SQL Server Docker images (2022 and 2025). Record both image digests and the PocketTSQL commit. Report all runs including failures. Cold start and memory measurements are separate.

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

## New comparisons

Use the manual **Compare PocketTSQL with SQL Server 2022 and 2025** workflow
to collect a separate run on a GitHub-hosted Linux x86_64 runner. Review the
license terms before opting in. Download the environment and raw log artifact,
including failed attempts. Shared runners can vary in available CPU, storage
and memory. Keep those results separate from the historical GCP measurements.
Use one run's complete three-engine table for a comparison. Do not combine the
fastest individual results across hosts or commits.
