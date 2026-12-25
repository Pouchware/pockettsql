This test compares native PocketTSQL with SQL Server 2022 and SQL Server 2025 in Docker sequentially on the exact same homogeneous Linux x86_64 VM (`--min-cpu-platform="Intel Ice Lake"`, verified single-architecture across all 8 vCPUs with zero CPU steal). We did not benchmark managed services such as Azure SQL Database, Azure SQL Managed Instance or Amazon RDS for SQL Server. These numbers cannot predict performance on those services or isolate the cost of Docker.

PocketTSQL completed about **56.4 million operations** with zero reported errors or timeouts in the sustained test. All three engines ran sequentially on the same Linux VM against one million rows with a secondary index.

## Results

Higher throughput (QPS) is better. For elapsed time (ms), lower is better.

| Workload | Conditions | PocketTSQL | SQL Server 2022 | SQL Server 2025 | Unit |
| --- | --- | ---: | ---: | ---: | --- |
| Point SELECT | 64 clients | 139,502 | 31,950 | 34,898 | QPS |
| Range SELECT | 16 clients · 10 rows | 91,160 | 21,865 | 22,392 | QPS |
| Mixed OLTP | 64 clients · 80% reads | 63,446 | 26,051 | 29,053 | QPS |
| UPDATE | 64 clients · 100% writes | 19,351 | 14,111 | 16,796 | QPS |
| GROUP BY | 1M rows · 5 runs | 31.13 | 28.93 | 22.98 | ms |
| Cold start | First successful `SELECT 1` | 174 | 4,663 | 5,026 | ms |

The throughput figures are medians of three 60-second runs after a 10-second warmup. GROUP BY is the median of five full-table queries immediately after the write workload. Cold start measures readiness separately.

## Latency

All values below are in milliseconds. Each cell shows **p50 / p99 / p99.9**.

| Workload | PocketTSQL | SQL Server 2022 | SQL Server 2025 |
| --- | ---: | ---: | ---: |
| Point SELECT | 0.211 / 3.39 / 5.21 | 1.92 / 4.02 / 6.51 | 1.79 / 3.34 / 4.36 |
| Range SELECT | 0.125 / 0.851 / 1.60 | 0.689 / 1.57 / 2.61 | 0.691 / 1.36 / 1.95 |
| Mixed OLTP | 0.292 / 4.87 / 6.58 | 1.68 / 9.84 / 24.72 | 1.66 / 7.45 / 24.01 |
| UPDATE | 3.20 / 4.55 / 21.61 | 3.75 / 23.90 / 58.48 | 2.85 / 25.75 / 72.22 |

SQL Server 2025 had a lower median write latency (`2.85 ms` vs `3.20 ms`) and faster median GROUP BY (`22.98 ms` vs `31.13 ms`). PocketTSQL sustained higher update throughput with 5.3–5.7x tighter p99 write latency and avoided SQL Server's 74–238 ms GROUP BY tail spikes.

## Footprint and setup

The stripped Linux server binary was 28.8 MiB (`36.4 MiB` unstripped). At idle PocketTSQL used 69.4 MiB of resident memory (`VmRSS`), including 49.1 MiB of anonymous heap (`RssAnon`) across 5 threads (`410.2 MiB` `RssAnon` immediately after 3 minutes of 100% write saturation). SQL Server 2022 reported 847.8 MiB of idle container memory and 4.77 GiB under load; SQL Server 2025 reported 599.8 MiB idle and 4.48 GiB under load. These measurements cover different scopes. Loading one million rows and building the secondary index took 43.21 seconds on PocketTSQL, 90.82 seconds on SQL Server 2022, and 127.98 seconds on SQL Server 2025.

## Methodology

- GCP `n2-standard-8` (`europe-west4-a`, `--min-cpu-platform="Intel Ice Lake"`), Ubuntu 24.04 LTS, 8 homogeneous Intel Xeon Ice Lake x86_64 vCPUs @ 2.60 GHz (1 NUMA node, `0` CPU steal ticks), 31 GiB RAM and 50 GB `pd-ssd`.
- Native PocketTSQL release (`64f0d524`, `rustc 1.101.0`, `--sql-version 2022`) with disk-backed WAL and `--synchronous full`. SQL Server 2022 and SQL Server 2025 in Docker (`29.1.3`) with host networking.
- Microsoft `go-mssqldb v1.12.0` (Go `1.25.0`) over loopback TCP, encryption disabled, 64 prewarmed connections.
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
