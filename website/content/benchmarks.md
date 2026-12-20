This test compares native PocketTSQL with SQL Server 2022 in Docker on the same Linux VM. The 2025 compatibility profile controls SQL behavior. We have no SQL Server 2025 performance measurement for this run. We did not benchmark managed services such as Azure SQL Database, Azure SQL Managed Instance or Amazon RDS for SQL Server. These numbers cannot predict performance on those services or isolate the cost of Docker.

PocketTSQL completed about **59.3 million operations** with zero reported errors or timeouts in the sustained test. Both engines ran on the same Linux VM against one million rows with a secondary index.

## Results

Higher throughput (QPS) is better. For elapsed time (ms), lower is better.

| Workload | Conditions | PocketTSQL | SQL Server 2022 | Unit |
| --- | --- | ---: | ---: | --- |
| Point SELECT | 64 clients | 148,104 | 37,644 | QPS |
| Range SELECT | 16 clients · 10 rows | 99,309 | 24,098 | QPS |
| Mixed OLTP | 64 clients · 80% reads | 64,164 | 30,570 | QPS |
| UPDATE | 64 clients · 100% writes | 18,432 | 13,686 | QPS |
| GROUP BY | 1M rows · 5 runs | 26.68 | 28.14 | ms |
| Cold start | First successful `SELECT 1` | 104 | 4,402 | ms |

The throughput figures are medians of three 60-second runs after a 10-second warmup. GROUP BY is the median of five full-table queries after the write workload. Cold start measures readiness separately.

## Latency

All values below are in milliseconds. Each cell shows **p50 / p99 / p99.9**.

| Workload | PocketTSQL | SQL Server 2022 |
| --- | ---: | ---: |
| Point SELECT | 0.199 / 3.38 / 5.13 | 1.63 / 3.41 / 6.40 |
| Range SELECT | 0.111 / 0.892 / 2.33 | 0.628 / 1.36 / 2.45 |
| Mixed OLTP | 0.226 / 4.99 / 6.22 | 1.44 / 8.05 / 20.25 |
| UPDATE | 3.42 / 4.24 / 21.44 | 3.38 / 33.53 / 83.57 |

SQL Server had a slightly lower median write latency. PocketTSQL had a lower p99 write latency and handled more updates per second.

## Footprint and setup

The Linux server binary was 24 MiB. At idle PocketTSQL used 27.2 MiB of resident memory (VmRSS), including 13.0 MiB of anonymous heap (RssAnon) across 4 threads (72.0 MiB RssAnon under 1M-row 64-connection load; 202.8 MiB immediately after 3 minutes of 100% write saturation). SQL Server reported 845.9 MiB of idle container memory and 4.77 GiB under load. These measurements cover different scopes. Loading one million rows and building the index took 20.00 seconds on PocketTSQL and 83.16 seconds on SQL Server.

## Methodology

- GCP n2-standard-8, Ubuntu 24.04, 8 x86_64 vCPUs, 31 GiB RAM and SSD storage.
- Native PocketTSQL release with disk-backed WAL and `--synchronous full`. SQL Server 2022 in Docker with host networking.
- Microsoft go-mssqldb 1.8.0 over loopback TCP, encryption disabled, 64 prewarmed connections.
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
