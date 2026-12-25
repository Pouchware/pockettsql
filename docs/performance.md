# Performance & Resource Characteristics

This test compares native PocketTSQL with SQL Server 2022 and SQL Server 2025 in Docker sequentially on the exact same homogeneous Linux x86_64 VM (`--min-cpu-platform="Intel Ice Lake"`, verified single-architecture across all 8 vCPUs with `0` CPU steal ticks across all three runs). We did not benchmark managed services such as Azure SQL Database, Azure SQL Managed Instance or Amazon RDS for SQL Server. These numbers cannot predict performance on those services or isolate the cost of Docker.

PocketTSQL is built for low-overhead, fast-starting OLTP and tight developer/CI feedback loops—especially compared to running Microsoft SQL Server inside Docker.

To avoid small-dataset cache illusions, mixed-architecture cloud vCPU skew, and macOS Docker Desktop VM bias, the **primary benchmark** below was measured on a clean homogeneous Linux x86_64 cloud VM with **1,000,000 rows + secondary index**, **`10s` warmup + `3 × 60s` repeated sustained runs** per workload, strict per-commit `fsync` (`--synchronous full`) on PocketTSQL, and `--network=host` on SQL Server 2022 and 2025 (zero Docker NAT bridge overhead), using the **same official Microsoft Go driver (`github.com/microsoft/go-mssqldb v1.12.0`)** and the **exact same harness** ([`tests/go-compat/cmd/bench/main.go`](../tests/go-compat/cmd/bench/main.go)).

## 1. Primary Sustained Benchmark: 1,000,000 Rows × 3 × 60s (Linux x86_64, Three-Engine)

### Test Environment

| Component | Exact Version / Spec |
| --- | --- |
| **Machine** | GCP `n2-standard-8` (`europe-west4-a`, `--min-cpu-platform="Intel Ice Lake"`) — 8 homogeneous vCPUs (`Intel(R) Xeon(R) CPU @ 2.60GHz`, family 6 model 106 stepping 6, 4 cores / 8 threads, 1 NUMA node, `0` steal ticks across 2.02M ticks), 31 GiB RAM, `pd-ssd` 50 GB |
| **OS / Kernel** | Ubuntu 24.04 LTS (`Linux 7.0.0-1022-gcp x86_64`) |
| **PocketTSQL** | Release build (`64f0d524`, `rustc 1.101.0`, `mimalloc`, `--sql-version 2022`), disk-backed WAL (`--data-dir`), **strict `--synchronous full`** (per-commit `fsync` parity with SQL Server transaction log) |
| **SQL Server 2022** | `mcr.microsoft.com/mssql/server@sha256:aa8b3d8c1fcfbc2613c30c9f47df4cdb83cca7d1af3793809be23d9268dc8aff` (`2022-latest`), Docker `29.1.3`, `--network=host` |
| **SQL Server 2025** | `mcr.microsoft.com/mssql/server@sha256:8b39805405ae65bd6342cc9e848ee8fe33f7af819b85899654610c368ebfb901` (`2025-latest`), Docker `29.1.3`, `--network=host` |
| **Client Driver** | Go `1.25.0` + `github.com/microsoft/go-mssqldb v1.12.0`, `encrypt=disable`, 64-connection pre-warmed pool |
| **Schema & Dataset** | `dbo.bench_accounts (id INT PRIMARY KEY, customer_id INT, balance INT, status INT, payload NVARCHAR(100))` + `CREATE INDEX ix_bench_accounts_customer ON dbo.bench_accounts (customer_id)` — **1,000,000 rows** (`121 MiB` main `.db` file on PocketTSQL) |
| **Methodology** | `10s` warmup + `3 × 60s` independent timed runs per workload sequentially on the **exact same VM**; exact microsecond latency histogram (`p50`, `p95`, `p99`, `p99.9`); median and min–max reported across all 3 runs |

### Startup, Bulk Load & Footprint

| Metric | PocketTSQL (`--data-dir`, `WAL full`) | SQL Server 2022 (`--network=host`) | SQL Server 2025 (`--network=host`) | Ratio vs. 2022 / 2025 |
| --- | ---: | ---: | ---: | ---: |
| **Artifact size** | **28.8 MiB** stripped binary (`36.4 MiB` unstripped) | **2.2 GB** container image | **2.2 GB** container image | **78x smaller** |
| **Cold start to first `SELECT 1`** | **174 ms** (`READY_MS=169.6`) | **4,663 ms** (`READY_MS=4501.4`) | **5,026 ms** (`READY_MS=4894.2`) | **26.8x / 28.9x faster** |
| **Idle memory** | **49.1 MiB** `RssAnon` (`69.4 MiB` `VmRSS`, 5 threads) | **847.8 MiB** container RAM | **599.8 MiB** container RAM | **12–17x / 8.6–12x less RAM** |
| **Post-1M-row 64-conn heap memory** | **410.2 MiB** `RssAnon` (`1,635 MiB` `VmRSS` w/ `1,225 MiB` mmap `RssFile`) | **4.765 GiB** (`4,879 MiB`) container RAM | **4.482 GiB** (`4,590 MiB`) container RAM | **11.9x / 11.2x less RAM** |
| **1M-row + secondary index seed** | **43.21 s** | **90.82 s** | **127.98 s** | **2.10x / 2.96x faster** |

### Sustained Throughput & Tail Latency (1M Rows, Median of 3 × 60s Runs)

| Workload | PocketTSQL (`WAL full`) Med QPS (Min..Max) | PocketTSQL p50 / p99 / p99.9 | SQL Server 2022 Med QPS (Min..Max) | SQL Server 2022 p50 / p99 / p99.9 | SQL Server 2025 Med QPS (Min..Max) | SQL Server 2025 p50 / p99 / p99.9 | PocketTSQL vs. 2022 / 2025 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| **64-conn 80/20 Mixed OLTP** | **63,446** (`63,366..63,448`) | **`292 µs`** / **`4.87 ms`** / **`6.58 ms`** | **26,051** (`25,909..26,405`) | `1.68 ms` / `9.84 ms` / `24.72 ms` | **29,053** (`28,731..29,166`) | `1.66 ms` / `7.45 ms` / `24.01 ms` | **2.44x / 2.18x QPS** (**3.7x** lower p99.9) |
| **64-conn Point `SELECT`** | **139,502** (`139,488..140,138`) | **`211 µs`** / `3.39 ms` / `5.21 ms` | **31,950** (`30,769..33,156`) | `1.92 ms` / `4.02 ms` / `6.51 ms` | **34,898** (`34,836..35,132`) | `1.79 ms` / `3.34 ms` / `4.36 ms` | **4.37x / 4.00x QPS** (**8.5–9.1x** lower p50) |
| **16-conn Index Range `SELECT` (10 rows)** | **91,160** (`91,075..91,360`) | **`125 µs`** / **`851 µs`** / **`1.60 ms`** | **21,865** (`21,762..22,077`) | `689 µs` / `1.57 ms` / `2.61 ms` | **22,392** (`22,377..22,507`) | `691 µs` / `1.36 ms` / `1.95 ms` | **4.17x / 4.07x QPS** (**5.5x** lower p50) |
| **64-conn Concurrent `UPDATE` (100% writes)** | **19,351** (`17,552..20,913`) | `3.20 ms` / **`4.55 ms`** / **`21.61 ms`** | **14,111** (`13,698..14,210`) | `3.75 ms` / `23.90 ms` / `58.48 ms` | **16,796** (`16,288..17,311`) | `2.85 ms` / `25.75 ms` / `72.22 ms` | **1.37x / 1.15x QPS** (**5.3–5.7x** lower p99) |
| **1M-row Full-Table `GROUP BY`** *(5 runs)* | **31.13 ms** (`26.70..40.97 ms`) | — | **28.93 ms** (`27.81..73.80 ms`) | — | **22.98 ms** (`22.73..237.88 ms`) | — | SQL Server faster on median; PocketTSQL **1.8–5.8x** lower max |

> **Sustained stability, memory & WAL note:** Across the 12+ minute sustained run on 1M rows, PocketTSQL executed **~56.4 million operations** (including **3.47 million** strict-`fsync` concurrent `UPDATE`s) with **zero timeouts, zero errors, `0` CPU steal ticks, and <0.5% run-to-run variance** on read/mixed workloads. Anonymous heap usage (`RssAnon` via `/proc/$PID/status`) is **49.1 MiB** idle (`69.4 MiB` `VmRSS`, 5 threads) and **410.2 MiB** immediately after 3 full minutes of 100% 64-connection write saturation (vs. **4.765 GiB** on SQL Server 2022 and **4.482 GiB** on SQL Server 2025—**11–17x less RAM**). Note that `RssFile` (`1,225 MiB`) reflects shared Linux page-cache `mmap` mappings across I/O shards and the WAL file rather than private heap; during 3 uninterrupted minutes of 100% 64-conn `UPDATE` saturation, the `-wal` file grew to `15 GiB` while background `PASSIVE` checkpoints flushed dirty frames without stalling `WriteCoordinator`, which explains why the immediately-following 5-run `GROUP BY` measured `31.13 ms` median (`26.70..40.97 ms`) against SQL Server 2022 (`28.93 ms`, max `73.80 ms`) and SQL Server 2025 (`22.98 ms`, max `237.88 ms`).

### What the 1M-Row Sustained Numbers Show

- **Startup & bulk load:** PocketTSQL starts **27–29x faster** (`174 ms` vs `4.66 s` / `5.03 s`) and seeds 1M rows + a secondary index **2.1–3.0x faster** (`43.2 s` vs `90.8 s` / `128.0 s`).
- **Point & index-range reads at scale:** Even on a 1M-row B-tree with 64 concurrent connections over 3 full minutes, PocketTSQL sustains **139,502 QPS** (**4.37x** SQL Server 2022, **4.00x** SQL Server 2025) with `p50 = 211 µs`, and **91,160 QPS** (**4.17x** SQL Server 2022, **4.07x** SQL Server 2025) on 10-row secondary-index range lookups (`p50 = 125 µs`, `p99 = 851 µs`, `p99.9 = 1.60 ms`).
- **Realistic 80/20 Mixed OLTP (strict `fsync`):** PocketTSQL sustains **63,446 QPS** vs. **26,051 QPS** (SQL Server 2022, **2.44x**) and **29,053 QPS** (SQL Server 2025, **2.18x**) with **5.7x lower p50** (`292 µs` vs `1.66–1.68 ms`) and **3.7x tighter p99.9** (`6.58 ms` vs `24.01–24.72 ms`).
- **100% write-heavy concurrent `UPDATE`s (strict `fsync`):** Natural group commit on `WriteCoordinator` sustains **19,351 UPDATE/s** (**1.37x** SQL Server 2022's `14,111`, **1.15x** SQL Server 2025's `16,796`) with **5.3–5.7x tighter p99** (`4.55 ms` vs `23.90–25.75 ms`) and **2.7–3.3x tighter p99.9** (`21.61 ms` vs `58.48–72.22 ms`).
- **1M-row full-table `GROUP BY`:** Immediately after 3.47M concurrent updates, PocketTSQL's direct parallel B-tree leaf scanner (`btree_scan.rs`) completes in **`31.13 ms`** median (`26.70..40.97 ms`) vs. SQL Server 2022's **`28.93 ms`** (`27.81..73.80 ms`) and SQL Server 2025's **`22.98 ms`** (`22.73..237.88 ms`)—slightly behind on median under a 15 GiB un-truncated WAL while avoiding SQL Server's 74–238 ms tail spikes.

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
