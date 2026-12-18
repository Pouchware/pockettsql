# Performance & Resource Characteristics

PocketTSQL is built for low-overhead, high-throughput OLTP and fast feedback loops—especially compared to running Microsoft SQL Server inside Docker for local development, CI/CD, edge deployments, or database-per-tenant workloads.

## PocketTSQL vs. SQL Server in Docker

| Dimension | PocketTSQL (`pockettsql-server`) | SQL Server in Docker (`mssql/server:2022-latest`) |
| --- | --- | --- |
| **Distribution** | Single native binary (~20 MB), zero runtime deps | ~1.5 GB Linux container image |
| **Platforms** | Native macOS (Apple Silicon & Intel), Linux, Windows | Linux x86_64 (requires Rosetta/QEMU emulation on Apple Silicon) |
| **Cold start to first query** | **< 50 ms** | **15–45 s** |
| **Minimum memory** | **~15–25 MB** idle; **+2.0–2.5 MiB** RSS delta at 64 concurrent connections | **2 GB minimum** required to start (~700 MB–1.5 GB idle RSS) |
| **Database isolation** | 1 SQLite file per database (or `--memory` for ephemeral CI runs) | Shared instance memory + `.mdf`/`.ldf` page files |
| **Steady-state OLTP heap allocs** | **`0` allocations / `0` bytes** per query on compiled fast path | Managed SQLOS buffer pool & plan cache |
| **Write concurrency model** | SQLite WAL + inline Natural Group Commit (~41k–44k UPDATE/s at 64 conns) | Multi-writer row/page locking & Hekaton In-Memory OLTP |

## Measured Throughput (Release Build)

Measured on Apple Silicon (M-series, macOS arm64) with the built-in release benchmark suite (`crates/pockettsql-server/tests/perf_zero_alloc_test.rs`):

| Benchmark | Measured Result | Notes |
| --- | --- | --- |
| **Steady-state TDS SELECT & `sp_executesql`** (2,000 queries) | **`alloc_count = 0`, `alloc_bytes = 0`** | Zero heap allocations on compiled read path |
| **64-connection RSS stability** (32,000 queries) | **+2.0–2.5 MiB RSS delta** | Flat memory under concurrency (`< 12 MiB` CI gate) |
| **1-thread in-process SELECT** | **2.21M QPS** | `232%` of raw SQLite autocommit |
| **8-thread concurrent SELECT** | **10.51M QPS** | `80.3%` of raw SQLite snapshot ceiling |
| **64-connection Pure-OLTP TCP SELECT** | **128k–137k QPS** | `77–84%` of raw TCP echo ceiling |
| **64-connection TLS (`Encrypt=Require`) SELECT** | **132k–137k QPS** | Full TLS 1.3 + MS-TDS framing |
| **64-connection concurrent UPDATE** | **41k–44k QPS** | Natural Group Commit over SQLite WAL |
| **1-connection TCP INSERT** | **~20k QPS** | `~62k QPS` in-process |

## Why PocketTSQL Is Fast on OLTP

1. **Zero-allocation compiled fast path**: Parameterized `sp_executesql` RPCs and simple ad-hoc `SELECT`/`INSERT`/`UPDATE`/`DELETE` queries hit a shared compiled plan cache and stream TDS `ROW` tokens directly from SQLite `sqlite3_stmt` cells into reusable buffers.
2. **Inline Natural Group Commit**: Concurrent writers on the same database coalesce into batched SQLite WAL commits on a dedicated shard writer without per-query lock thrashing.
3. **Epoch-gated WAL reads & mmap**: Read paths leverage SQLite WAL shared snapshots with minimal contention across threads.

## Where SQL Server Still Wins (Honest Trade-offs)

PocketTSQL is **not** a drop-in replacement for every SQL Server workload. SQL Server's native storage engine remains stronger for:

- **Massive single-database write concurrency**: SQLite WAL serializes commits per database file. PocketTSQL's group commit handles tens of thousands of writes/sec, and database-per-tenant architectures scale linearly across files, but a single database with hundreds of concurrent heavy write transactions will favor SQL Server.
- **Large analytical / warehouse scans**: SQL Server's native Columnstore indexes, batch-mode execution, and multi-gigabyte buffer pools outperform row-oriented SQLite B-trees on multi-million-row aggregations.
- **Native enterprise features**: CLR assemblies, Windows SSPI/Kerberos authentication, and Always On Availability Groups.

## Reproduce Locally

Run the release zero-allocation, RSS, and throughput benchmark suite:

```console
CARGO_INCREMENTAL=0 cargo test --release -p pockettsql-server \
  --test perf_zero_alloc_test -- --test-threads=1 --nocapture
```
