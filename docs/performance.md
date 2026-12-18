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
| **Dataset & Warmup** | `dbo.bench_items (id INT PRIMARY KEY, name NVARCHAR(100), val INT)` seeded with 1,000 rows + 200-query warmup |

### Footprint & Cold Start

| Metric | PocketTSQL (`--data-dir`) | SQL Server 2022 (Docker Linux) | Ratio |
| --- | ---: | ---: | ---: |
| **Artifact size** | **23.8 MiB** (`24,998,432 B` binary) | **2.2 GB** container image | **92x smaller** |
| **Cold start to first `SELECT 1`** | **159.6 ms** | **6,194.6 ms** (6.2 s) | **39x faster** |
| **Idle memory** | **25.3 MiB** RSS (`25,880 KB`) | **846.5 MiB** container RAM | **33.5x less RAM** |
| **Post-load memory** (after 64-conn run) | **275.6 MiB** RSS (`282,200 KB`) | **904.1 MiB** container RAM | **3.3x less RAM** |

### Query Throughput & Latency (Identical `go-mssqldb` Client)

| Workload | PocketTSQL `WAL normal` QPS (p50 / p99) | PocketTSQL `WAL full` QPS (p50 / p99) | SQL Server 2022 (`--network=host`) QPS (p50 / p99) |
| --- | ---: | ---: | ---: |
| **1-conn Point `SELECT` (ad-hoc)** (2,000 ops) | **5,974** (`159 µs` / `375 µs`) | **6,147** (`157 µs` / `383 µs`) | **2,761** (`363 µs` / `675 µs`) |
| **1-conn Point `SELECT` (`sp_executesql`)** (2,000 ops) | **5,199** (`193 µs` / `393 µs`) | **5,583** (`185 µs` / `261 µs`) | **3,135** (`300 µs` / `638 µs`) |
| **1-conn `INSERT` (autocommit)** (1,000 ops) | **1,476** (`638 µs` / `1.13 ms`) | **431** (`2.28 ms` / `3.17 ms`) | **449** (`2.18 ms` / `2.95 ms`) |
| **16-conn Concurrent `SELECT`** (10,000 ops) | **26,653** (`383 µs` / `1.63 ms`) | **24,319** (`406 µs` / `1.87 ms`) | **18,429** (`794 µs` / `2.05 ms`) |
| **64-conn Concurrent `SELECT`** (10,000 ops) | **18,512** (`1.30 ms` / `21.02 ms`) | **18,798** (`1.24 ms` / `20.10 ms`) | **19,288** (`2.84 ms` / `8.20 ms`) |
| **16-conn Concurrent `UPDATE`** (4,000 ops, disjoint) | **3,430** (`3.50 ms` / `21.62 ms`) | **612** (`3.21 ms` / `531.28 ms`) | **5,592** (`2.78 ms` / `7.38 ms`) |
| **64-conn Concurrent `UPDATE`** (4,000 ops, disjoint) | **3,286** (`16.96 ms` / `56.49 ms`) | **633** (`10.35 ms` / `1,233.08 ms`) | **10,522** (`5.54 ms` / `14.69 ms`) |
| **1-conn `GROUP BY` Aggregate** (500 ops, 2k rows) | **832** (`1.19 ms` / `1.49 ms`) | **726** (`1.37 ms` / `1.96 ms`) | **817** (`1.20 ms` / `1.50 ms`) |

### What the Linux Numbers Show (Honest Takeaways)

- **Startup & footprint:** PocketTSQL starts **39x faster** (`160 ms` vs `6.2 s`), ships as a **92x smaller** binary (`23.8 MiB` vs `2.2 GB`), and idles at **25 MiB** instead of **847 MiB**.
- **Low-to-medium concurrency reads (1–16 conns):** PocketTSQL is **1.4x–2.2x faster** with roughly half the median latency.
- **High-concurrency reads (64 conns):** Throughput is at **parity** (`18.5k–18.8k` vs `19.3k QPS`), with PocketTSQL delivering lower p50 (`1.24–1.30 ms` vs `2.84 ms`) and SQL Server 2022 delivering tighter p99 (`8.20 ms` vs `20.1–21.0 ms`).
- **Single-writer durability:** Under strict per-commit `fsync` (`--synchronous full`), PocketTSQL and SQL Server 2022 hit the exact same `pd-ssd` fsync ceiling (`431` vs `449 INSERT/s`, `2.28 ms` vs `2.18 ms` p50). Under default `--synchronous normal` (process-crash durable WAL), PocketTSQL reaches `1,476 INSERT/s` (**3.3x faster**).
- **Single-database concurrent writes (16–64 writers):** **SQL Server 2022 clearly wins** (`5.6k → 10.5k UPDATE/s`, `7.4–14.7 ms` p99) because SQL Server supports multi-writer page/row locking and parallel log flush, whereas SQLite WAL serializes commits per database file (`3.3k–3.4k UPDATE/s` on `normal`, `612–633 UPDATE/s` on `full`). PocketTSQL's write concurrency scales horizontally across separate databases (database-per-tenant) rather than inside a single hot table.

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
| **64-connection RSS stability** (32,000 queries) | **+2.5 MiB RSS delta** | Flat memory under concurrency (`< 12 MiB` CI gate) |
| **1-thread in-process `SELECT`** | **2.21M QPS** | `232%` of raw SQLite autocommit |
| **8-thread concurrent `SELECT`** | **10.51M QPS** | `80.3%` of raw SQLite snapshot ceiling |
| **64-connection Pure-OLTP TCP `SELECT`** | **128k–137k QPS** | `77–84%` of raw TCP echo ceiling |
| **64-connection TLS (`Encrypt=Require`) `SELECT`** | **136.6k QPS** | Full TLS 1.3 + MS-TDS framing |
| **64-connection concurrent `UPDATE`** | **44.1k QPS** | Natural Group Commit over SQLite WAL |

## Where SQL Server Still Wins

PocketTSQL is **not** a drop-in replacement for every SQL Server workload. SQL Server's native storage engine remains stronger for:

- **High single-database write concurrency:** As demonstrated on Linux `n2-standard-8` above (`10.5k` vs `3.3k` / `633 UPDATE/s` at 64 writers), SQL Server scales multi-writer workloads inside a single database far better than SQLite WAL's serialized commit model.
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
