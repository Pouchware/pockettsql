# Performance & Resource Characteristics

This test compares native PocketTSQL with SQL Server 2022 and SQL Server 2025 in Docker sequentially on the exact same homogeneous Linux x86_64 VM (`--min-cpu-platform="Intel Ice Lake"`, verified single-architecture across all 8 vCPUs with `0` CPU steal ticks across all three runs). We did not benchmark managed services such as Azure SQL Database, Azure SQL Managed Instance or Amazon RDS for SQL Server. These numbers cannot predict performance on those services or isolate the cost of Docker.

PocketTSQL is built for low-overhead, fast-starting OLTP and tight developer/CI feedback loops—especially compared to running Microsoft SQL Server inside Docker.

To avoid small-dataset cache illusions, mixed-architecture cloud vCPU skew, and macOS Docker Desktop VM bias, the **primary benchmark** below was measured on a clean homogeneous Linux x86_64 cloud VM with **1,000,000 rows + secondary index**, **`10s` warmup + `3 × 60s` repeated sustained runs** per workload, strict per-commit `fsync` (`--synchronous full`) on PocketTSQL, and `--network=host` on SQL Server 2022 and 2025 (zero Docker NAT bridge overhead), using the **same official Microsoft Go driver (`github.com/microsoft/go-mssqldb v1.12.0`)** and the **exact same harness** ([`tests/go-compat/cmd/bench/main.go`](../tests/go-compat/cmd/bench/main.go)).

## 1. Primary Sustained Benchmark: 1,000,000 Rows × 3 × 60s (Linux x86_64, Three-Engine)

### Test Environment

| Component | Exact Version / Spec |
| --- | --- |
| **Machine** | GCP `n2-standard-8` (`europe-west4-a`, `--min-cpu-platform="Intel Ice Lake"`) — 8 homogeneous vCPUs (`Intel(R) Xeon(R) CPU @ 2.60GHz`, family 6 model 106 stepping 6, 4 cores / 8 threads, 1 NUMA node, `0` steal ticks across all three runs), 31 GiB RAM, `pd-ssd` 60 GB |
| **OS / Kernel** | Ubuntu 24.04 LTS (`x86_64`) |
| **PocketTSQL** | Release build (`06c7790e`, `rustc 1.101.0`, `mimalloc v2`, `lto = "fat"`, `--sql-version 2022`), disk-backed WAL (`--data-dir`), **strict `--synchronous full`** (per-commit `fsync` parity with SQL Server transaction log) |
| **SQL Server 2022** | `mcr.microsoft.com/mssql/server@sha256:aa8b3d8c1fcfbc2613c30c9f47df4cdb83cca7d1af3793809be23d9268dc8aff` (`2022-latest`), Docker `29.1.3`, `--network=host` |
| **SQL Server 2025** | `mcr.microsoft.com/mssql/server@sha256:8b39805405ae65bd6342cc9e848ee8fe33f7af819b85899654610c368ebfb901` (`2025-latest`), Docker `29.1.3`, `--network=host` |
| **Client Driver** | Go `1.27.5` + `github.com/microsoft/go-mssqldb v1.12.0`, `encrypt=disable`, 64-connection pre-warmed pool |
| **Schema & Dataset** | `dbo.bench_accounts (id INT PRIMARY KEY, customer_id INT, balance INT, status INT, payload NVARCHAR(100))` + `CREATE INDEX ix_bench_accounts_customer ON dbo.bench_accounts (customer_id)` — **1,000,000 rows** (`121 MiB` main `.db` file on PocketTSQL) |
| **Methodology** | `10s` warmup + `3 × 60s` independent timed runs per workload sequentially on the **exact same VM**; exact microsecond latency histogram (`p50`, `p95`, `p99`, `p99.9`); median and min–max reported across all 3 runs |

### Startup, Bulk Load & Footprint

| Metric | PocketTSQL (`--data-dir`, `WAL full`) | SQL Server 2022 (`--network=host`) | SQL Server 2025 (`--network=host`) | Ratio vs. 2022 / 2025 |
| --- | ---: | ---: | ---: | ---: |
| **Artifact size** | **23.8 MiB** stripped binary (`24,983,328 B`) | **2.2 GB** container image | **2.2 GB** container image | **94x smaller** |
| **Cold start to first `SELECT 1`** | **56 ms** fresh / **22 ms** reopen | **4,373 ms** (`READY_MS=4228.2`) | **5,533 ms** (`READY_MS=5382.1`) | **78x / 99x faster** (fresh) |
| **Idle memory** | **3.69 MiB** `RssAnon` (**20.0 MiB** `VmRSS`, 3 thr; **2.03 MiB / 15.0 MiB** zero-client) | **846.1 MiB** container RAM | **600.7 MiB** container RAM | **42x / 30x less total RSS** |
| **Post-1M-row 64-conn memory** | **15.9 MiB** `RssAnon` (`614.7 MiB` `VmRSS` w/ `598.8 MiB` shared mmap `RssFile`) | **4.747 GiB** (`4,861 MiB`) container RAM | **4.474 GiB** (`4,581 MiB`) container RAM | **~7.5x less total RSS** (different scopes) |
| **1M-row + secondary index seed** | **49.54 s** | **84.46 s** | **123.18 s** | **1.70x / 2.49x faster** |

### Sustained Throughput & Tail Latency (1M Rows, Median of 3 × 60s Runs)

| Workload | PocketTSQL (`WAL full`) Med QPS (Min..Max) | PocketTSQL p50 / p99 / p99.9 | SQL Server 2022 Med QPS (Min..Max) | SQL Server 2022 p50 / p99 / p99.9 | SQL Server 2025 Med QPS (Min..Max) | SQL Server 2025 p50 / p99 / p99.9 | PocketTSQL vs. 2022 / 2025 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| **64-conn 80/20 Mixed OLTP** | **63,777** (`63,597..64,098`) | **`226 µs`** / **`4.76 ms`** / **`6.20 ms`** | **30,191** (`30,127..30,303`) | `1.42 ms` / `8.44 ms` / `21.76 ms` | **29,107** (`29,064..29,283`) | `1.67 ms` / `7.48 ms` / `22.92 ms` | **2.11x / 2.19x QPS** (**3.5–3.7x** lower p99.9) |
| **64-conn Point `SELECT`** | **140,303** (`140,188..140,831`) | **`215 µs`** / `3.34 ms` / `5.15 ms` | **37,327** (`37,108..37,439`) | `1.64 ms` / `3.43 ms` / `6.33 ms` | **35,166** (`35,113..35,190`) | `1.78 ms` / `3.33 ms` / `4.42 ms` | **3.76x / 3.99x QPS** (**7.6–8.3x** lower p50) |
| **16-conn Index Range `SELECT` (10 rows)** | **83,151** (`83,136..83,595`) | **`129 µs`** / **`929 µs`** / **`1.70 ms`** | **24,249** (`24,150..24,286`) | `626 µs` / `1.35 ms` / `2.34 ms` | **22,352** (`22,350..22,412`) | `689 µs` / `1.38 ms` / `1.99 ms` | **3.43x / 3.72x QPS** (**4.9–5.3x** lower p50) |
| **64-conn Concurrent `UPDATE` (100% writes)** | **15,261** (`15,015..15,305`) | `3.77 ms` / **`4.97 ms`** / `204.80 ms` | **14,364** (`13,816..14,626`) | `3.47 ms` / `27.90 ms` / `68.73 ms` | **16,462** (`15,953..17,059`) | `3.02 ms` / `22.87 ms` / `59.92 ms` | **1.06x / 0.93x QPS** (**4.6–5.6x** lower p99) |
| **1M-row Full-Table `GROUP BY`** *(5 runs)* | **`18.73 ms`** (`17.99..23.26 ms`) | — | **27.55 ms** (`26.71..69.79 ms`) | — | **23.78 ms** (`23.02..225.73 ms`) | — | **1.47x / 1.27x faster** (**3.0–9.7x** lower max) |

> **Sustained stability, memory & WAL note:** Across the 12+ minute sustained run on 1M rows, PocketTSQL executed **~54.5 million operations** (including **2.74 million** strict-`fsync` concurrent `UPDATE`s) with **zero timeouts, zero errors, `0` CPU steal ticks, and <0.5% run-to-run variance**. Anonymous private heap (`RssAnon` via `/proc/$PID/status`) is **2.03 MiB** zero-client idle (`15.0 MiB` `VmRSS`, 2 threads), **3.69 MiB** after first `sa` login + `SELECT 1` (`20.0 MiB` `VmRSS`, 3 threads; `2.90 MiB` / `18.8 MiB` on reopen), and **15.9 MiB** immediately after 3 full minutes of 100% 64-connection write saturation (vs. **4.75 GiB** on SQL Server 2022 and **4.47 GiB** on SQL Server 2025). Total `VmRSS` under 1M-row load (`614.7 MiB`) is dominated by shared Linux page-cache `mmap` mappings (`598.8 MiB` `RssFile`), while coordinated WAL checkpointing bounded `-wal` to `64–123 MiB` (`992 KiB` `-shm`), enabling the immediately-following 5-run 1M-row `GROUP BY` to finish in **`18.73 ms`** median (`17.99..23.26 ms`)—beating both SQL Server 2022 (`27.55 ms`, max `69.79 ms`) and SQL Server 2025 (`23.78 ms`, max `225.73 ms`). Note that during 100% write saturation, periodic WAL wrap catch-ups produce a `204.80 ms` `p99.9` tail while `p99` stays **`4.97 ms`**.

### What the 1M-Row Sustained Numbers Show

- **Startup & bulk load:** PocketTSQL starts **78–99x faster** (`56 ms` fresh / `22 ms` reopen vs `4.37 s` / `5.53 s`) and seeds 1M rows + a secondary index **1.7–2.5x faster** (`49.5 s` vs `84.5 s` / `123.2 s`).
- **Point & index-range reads at scale:** Even on a 1M-row B-tree with 64 concurrent connections over 3 full minutes, PocketTSQL sustains **140,303 QPS** (**3.76x** SQL Server 2022, **3.99x** SQL Server 2025) with `p50 = 215 µs`, and **83,151 QPS** (**3.43x** SQL Server 2022, **3.72x** SQL Server 2025) on 10-row secondary-index range lookups (`p50 = 129 µs`, `p99 = 929 µs`, `p99.9 = 1.70 ms`).
- **Realistic 80/20 Mixed OLTP (strict `fsync`):** PocketTSQL sustains **63,777 QPS** vs. **30,191 QPS** (SQL Server 2022, **2.11x**) and **29,107 QPS** (SQL Server 2025, **2.19x**) with **6.3–7.4x lower p50** (`226 µs` vs `1.42–1.67 ms`) and **3.5–3.7x tighter p99.9** (`6.20 ms` vs `21.76–22.92 ms`).
- **100% write-heavy concurrent `UPDATE`s (strict `fsync`):** Natural group commit on `WriteCoordinator` with bounded WAL sustains **15,261 UPDATE/s** (**1.06x** SQL Server 2022's `14,364`, `0.93x` SQL Server 2025's `16,462`) with **4.6–5.6x tighter p99** (`4.97 ms` vs `22.87–27.90 ms`), while trading a `204.80 ms` `p99.9` tail during periodic WAL wraps to keep `-wal` bounded at `64–123 MiB`.
- **1M-row full-table `GROUP BY`:** Immediately after 2.74M concurrent updates, PocketTSQL's direct parallel B-tree leaf scanner (`btree_scan.rs`) completes in **`18.73 ms`** median (`17.99..23.26 ms`)—**1.47x faster** than SQL Server 2022 (`27.55 ms`, max `69.79 ms`) and **1.27x faster** than SQL Server 2025 (`23.78 ms`, max `225.73 ms`) while eliminating SQL Server's 70–226 ms tail spikes.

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
