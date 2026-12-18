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

| Metric | PocketTSQL (`--data-dir`) | SQL Server 2022 (Docker Linux) | Ratio |
| --- | ---: | ---: | ---: |
| **Artifact size** | **23.8 MiB** (`24,999,128 B` binary) | **2.2 GB** container image | **92x smaller** |
| **Cold start to first `SELECT 1`** | **160.0 ms** | **6,099.3 ms** (6.1 s) | **38x faster** |
| **Idle memory** | **25.4 MiB** RSS (`26,032 KB`) | **846.9 MiB** container RAM | **33x less RAM** |
| **Post-load memory** (after 64-conn run) | **325.9 MiB** RSS (`333,752 KB`) | **904.4 MiB** container RAM | **2.8x less RAM** |

### Query Throughput & Latency (Identical `go-mssqldb` Client)

| Workload | PocketTSQL `WAL normal` QPS (p50 / p99) | PocketTSQL `WAL full` QPS (p50 / p99) | SQL Server 2022 (`--network=host`) QPS (p50 / p99) |
| --- | ---: | ---: | ---: |
| **1-conn Point `SELECT` (ad-hoc)** (2,000 ops) | **12,095** (`78 µs` / `196 µs`) | **11,359** (`82 µs` / `178 µs`) | **2,301** (`436 µs` / `837 µs`) |
| **1-conn Point `SELECT` (`sp_executesql`)** (2,000 ops) | **11,294** (`81 µs` / `202 µs`) | **10,384** (`89 µs` / `197 µs`) | **2,942** (`318 µs` / `612 µs`) |
| **1-conn `INSERT` (autocommit)** (1,000 ops) | **5,309** (`163 µs` / `397 µs`) | **570** (`1.74 ms` / `2.36 ms`) | **462** (`2.12 ms` / `3.06 ms`) |
| **16-conn Concurrent `SELECT`** (10,000 ops) | **76,030** (`145 µs` / `1.05 ms`) | **75,332** (`145 µs` / `1.19 ms`) | **18,495** (`809 µs` / `1.94 ms`) |
| **64-conn Concurrent `SELECT`** (10,000 ops) | **77,769** (`350 µs` / `4.90 ms`) | **78,937** (`372 µs` / `4.71 ms`) | **19,666** (`3.03 ms` / `7.38 ms`) |
| **16-conn Concurrent `UPDATE`** (4,000 ops, disjoint) | **48,189** (`269 µs` / `985 µs`) | **5,605** (`2.71 ms` / `3.93 ms`) | **5,485** (`2.83 ms` / `5.50 ms`) |
| **64-conn Concurrent `UPDATE`** (4,000 ops, disjoint) | **55,710** (`647 µs` / `12.39 ms`) | **20,316** (`3.04 ms` / `5.49 ms`) | **9,384** (`6.20 ms` / `16.06 ms`) |
| **1-conn `GROUP BY` Aggregate** (500 ops, 2k rows) | **1,365** (`709 µs` / `1.12 ms`) | **1,261** (`776 µs` / `1.13 ms`) | **801** (`1.22 ms` / `1.88 ms`) |

### What the Linux Numbers Show (Honest Takeaways)

- **Startup & footprint:** PocketTSQL starts **38x faster** (`160 ms` vs `6.1 s`), ships as a **92x smaller** binary (`23.8 MiB` vs `2.2 GB`), and idles at **25 MiB** instead of **847 MiB**.
- **Point reads (1–64 conns):** PocketTSQL is **3.5x–5.3x faster** across every concurrency level, reaching **78,937 QPS** at 64 connections (vs `19,666 QPS` on SQL Server 2022) with **1.6x lower p99 latency** (`4.71 ms` vs `7.38 ms`).
- **Single-writer durability:** Under strict per-commit `fsync` (`--synchronous full`), PocketTSQL slightly edges out SQL Server 2022 (`570` vs `462 INSERT/s`, `1.74 ms` vs `2.12 ms` p50). Under default `--synchronous normal` (process-crash durable WAL), PocketTSQL reaches `5,309 INSERT/s` (**11.5x faster**).
- **Concurrent autocommit writes (16–64 writers):** Because `WriteCoordinator` coalesces concurrent writers asynchronously (`op.await`, zero worker-thread blocking) into batched WAL commits (`9,000` write ops in `1,625` commits under `WAL full`), PocketTSQL **matches SQL Server 2022 at 16 writers** (`5,605` vs `5,485 UPDATE/s`) and **outperforms SQL Server 2022 by 2.2x at 64 writers** even under strict `fsync` (`20,316` vs `9,384 UPDATE/s`, p99 `5.49 ms` vs `16.06 ms`)—and **5.9x** under `WAL normal` (`55,710 UPDATE/s`).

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
| **64-connection Pure-OLTP TCP `SELECT`** | **118k–137k QPS** | `73–84%` of raw TCP echo ceiling |
| **64-connection TLS (`Encrypt=Require`) `SELECT`** | **118.9k–136.6k QPS** | Full TLS 1.3 + MS-TDS framing |
| **64-connection concurrent `UPDATE`** | **96.3k QPS** | Natural Group Commit over SQLite WAL |

## Where SQL Server Still Wins

PocketTSQL is **not** a drop-in replacement for every SQL Server workload. SQL Server's native storage engine remains stronger for:

- **Long-running multi-writer explicit transactions:** While PocketTSQL's async Natural Group Commit scales autocommit OLTP writes beyond SQL Server 2022 (`20.3k` vs `9.4k UPDATE/s` at 64 writers under `fsync`), SQL Server's row/page-level locking remains stronger when dozens of long-running multi-statement `BEGIN TRAN ... COMMIT` transactions hold locks concurrently on the same database.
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
