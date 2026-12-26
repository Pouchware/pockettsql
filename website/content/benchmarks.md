This test compares native PocketTSQL with SQL Server 2022 and SQL Server 2025 in Docker sequentially on the exact same homogeneous Linux x86_64 VM (`--min-cpu-platform="Intel Ice Lake"`, verified single-architecture across all 8 vCPUs with zero CPU steal). We did not benchmark managed services such as Azure SQL Database, Azure SQL Managed Instance or Amazon RDS for SQL Server. These numbers cannot predict performance on those services or isolate the cost of Docker.

PocketTSQL completed about **54.5 million operations** with zero reported errors or timeouts in the sustained test. All three engines ran sequentially on the same Linux VM against one million rows with a secondary index.

## Results

Higher throughput (QPS) is better. For elapsed time (ms), lower is better.

| Workload | Conditions | PocketTSQL | SQL Server 2022 | SQL Server 2025 | Unit |
| --- | --- | ---: | ---: | ---: | --- |
| Point SELECT | 64 clients | 140,303 | 37,327 | 35,166 | QPS |
| Range SELECT | 16 clients · 10 rows | 83,151 | 24,249 | 22,352 | QPS |
| Mixed OLTP | 64 clients · 80% reads | 63,777 | 30,191 | 29,107 | QPS |
| UPDATE | 64 clients · 100% writes | 15,261 | 14,364 | 16,462 | QPS |
| GROUP BY | 1M rows · 5 runs | 18.73 | 27.55 | 23.78 | ms |
| Cold start | First successful `SELECT 1` | 56 | 4,373 | 5,533 | ms |

The throughput figures are medians of three 60-second runs after a 10-second warmup. GROUP BY is the median of five full-table queries immediately after the write workload. Cold start measures readiness separately (`56 ms` fresh, `22 ms` reopening an existing data directory).

## Latency

All values below are in milliseconds. Each cell shows **p50 / p99 / p99.9**.

| Workload | PocketTSQL | SQL Server 2022 | SQL Server 2025 |
| --- | ---: | ---: | ---: |
| Point SELECT | 0.215 / 3.34 / 5.15 | 1.64 / 3.43 / 6.33 | 1.78 / 3.33 / 4.42 |
| Range SELECT | 0.129 / 0.929 / 1.70 | 0.626 / 1.35 / 2.34 | 0.689 / 1.38 / 1.99 |
| Mixed OLTP | 0.226 / 4.76 / 6.20 | 1.42 / 8.44 / 21.76 | 1.67 / 7.48 / 22.92 |
| UPDATE | 3.77 / 4.97 / 204.80 | 3.47 / 27.90 / 68.73 | 3.02 / 22.87 / 59.92 |

SQL Server 2025 sustained slightly higher 100%-write UPDATE throughput (`16,462` vs `15,261` QPS) and lower median write latency (`3.02 ms` vs `3.77 ms`). PocketTSQL delivered 4.6–5.6x tighter p99 write latency (`4.97 ms` vs `22.87–27.90 ms`) and completed the post-write 1M-row GROUP BY faster than both SQL Server 2022 and SQL Server 2025 (`18.73 ms`, max `23.26 ms` vs `69.79 ms` / `225.73 ms`), with periodic WAL-wrap checkpoints accounting for the `204.80 ms` p99.9 write tail.

## Footprint and setup

The stripped Linux server binary was 23.8 MiB. At zero-client idle PocketTSQL used 15.0 MiB of resident memory (`VmRSS`), including 2.03 MiB of anonymous heap (`RssAnon`) across 2 threads; after the first `sa` login and `SELECT 1`, resident memory was 20.0 MiB (`3.69 MiB` `RssAnon`, 3 threads; `18.8 MiB` / `2.90 MiB` on reopen), and `15.9 MiB` `RssAnon` immediately after 3 minutes of 100% write saturation (`614.7 MiB` total `VmRSS` including shared page-cache mmap `RssFile`, with `-wal` bounded to `64–123 MiB`). SQL Server 2022 reported 846.1 MiB of idle container memory and 4.75 GiB under load; SQL Server 2025 reported 600.7 MiB idle and 4.47 GiB under load. These measurements cover different scopes. Loading one million rows and building the secondary index took 49.54 seconds on PocketTSQL, 84.46 seconds on SQL Server 2022, and 123.18 seconds on SQL Server 2025.

## Methodology

- GCP `n2-standard-8` (`europe-west4-a`, `--min-cpu-platform="Intel Ice Lake"`), Ubuntu 24.04 LTS, 8 homogeneous Intel Xeon Ice Lake x86_64 vCPUs @ 2.60 GHz (1 NUMA node, `0` CPU steal ticks), 31 GiB RAM and 60 GB `pd-ssd`.
- Native PocketTSQL release (`06c7790e`, `rustc 1.101.0`, `mimalloc v2`, `lto = "fat"`, `--sql-version 2022`) with disk-backed WAL and `--synchronous full`. SQL Server 2022 and SQL Server 2025 in Docker (`29.1.3`) with host networking.
- Microsoft `go-mssqldb v1.12.0` (Go `1.27.5`) over loopback TCP, encryption disabled, 64 prewarmed connections.
- One million accounts with a primary key on `id` and a secondary index on `customer_id`.

These results describe this dataset and hardware. Test your own transaction patterns before extrapolating. See the [recorded run and variance](https://github.com/Pouchware/pockettsql/blob/main/docs/performance.md).

## Reproduce the run

Run `./scripts/benchmark.sh --smoke` from the checkout with Rust and Go for a short sanity check. Omit the flag for the full native workload.

For a new three-engine run, use an isolated Linux x86_64 host with Docker. Host networking can expose TCP port 14399. Restrict inbound traffic. If you accept the SQL Server Developer license terms, run the following command.

```bash
ACCEPT_EULA=Y ./scripts/benchmark.sh --compare
```

The script runs the same sustained workloads sequentially on native PocketTSQL and both SQL Server Docker images (2022 and 2025). Record both image digests and the PocketTSQL commit. Report all runs including failures. Cold start and memory measurements are separate.

Use a disposable database. The benchmark creates and populates its own test table. From the repository root, build the server and driver.

```bash
cargo build --release --bin pockettsql-server
(cd tests/go-compat && go build -o /tmp/pockettsql-bench ./cmd/bench)
MSSQL_SA_PASSWORD='BenchPass123!' ./target/release/pockettsql-server \
  --data-dir "$(mktemp -d)" --host 127.0.0.1 --port 14398 --synchronous full
```

Once the server is listening, run the driver in a second terminal.

```bash
/tmp/pockettsql-bench --mode sustained --rows 1000000 --runs 3 --duration 60s --warmup 10s --port 14398 --password 'BenchPass123!' --label "PocketTSQL (WAL full)"
```

See the [benchmark guide](https://github.com/Pouchware/pockettsql/blob/main/docs/performance.md) for the Docker comparison and other platforms.
