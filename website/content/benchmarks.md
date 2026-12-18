These are short point-query and write tests on a small dataset. Use them to estimate development workloads, then measure your own queries and data.

## Results

Throughput in operations per second. Each row uses the same Microsoft Go driver for both servers. Higher is better.

| Workload | WAL normal | WAL full | SQL Server 2022 |
| --- | ---: | ---: | ---: |
| SELECT · 1 client, ad hoc | 13,592 | 12,273 | 3,106 |
| SELECT · 1 client, parameterized | 14,284 | 14,075 | 3,979 |
| INSERT · 1 client | 6,360 | 643 | 619 |
| SELECT · 16 clients | 86,164 | 89,090 | 22,749 |
| SELECT · 64 clients | 91,359 | 98,014 | 26,030 |
| UPDATE · 16 clients | 54,654 | 6,331 | 6,443 |
| UPDATE · 64 clients | 58,837 | 22,770 | 12,947 |
| GROUP BY · 1 client | 1,399 | 1,394 | 802 |

PocketTSQL uses SQLite WAL on disk. Compare the **full** column for per-commit synchronization. At 16 concurrent writers, SQL Server narrowly leads that configuration. The default **normal** mode trades some durability for throughput.

## Latency and memory

| Metric | PocketTSQL full | SQL Server 2022 |
| --- | ---: | ---: |
| First successful SELECT 1 | 160 ms | 5,334.8 ms |
| Idle memory | 46.7 MiB | 847.5 MiB |
| After workload | 223.9 MiB | 906.5 MiB |
| 64-client SELECT p50 | 258 µs | 2.25 ms |
| 64-client SELECT p99 | 3.94 ms | 6.88 ms |
| 64-client UPDATE p99 | 6.06 ms | 11.66 ms |

Memory is process RSS for PocketTSQL and container usage for SQL Server. Those measurements cover different scopes. The 24 MiB figure on the home page describes the compiled Linux server binary.

## Methodology

- GCP n2-standard-8, Linux x86_64, 8 vCPUs, 31 GiB RAM and SSD storage.
- Native PocketTSQL release build and SQL Server 2022 in Docker with host networking.
- Microsoft go-mssqldb 1.8.0 over loopback TCP, encryption disabled, 64 prewarmed connections.
- 1,000 seeded rows and 200 warmup queries. Concurrent tests run 10,000 point reads or 4,000 disjoint updates. The aggregate uses 2,000 rows after inserts.

These bursts do not measure sustained load, large scans or contention on a single row. The results are from [the recorded Linux run](https://github.com/PocketTSQL/pockettsql/blob/204285d/docs/performance.md).

## Reproduce the run

Use a disposable database. The benchmark creates and populates its own test table. From the repository root, build the server and driver.

```bash
cargo build --release --bin pockettsql-server
(cd tests/go-compat && go build -o /tmp/pockettsql-bench ./cmd/bench)
MSSQL_SA_PASSWORD='BenchPass123!' ./target/release/pockettsql-server \
  --data-dir "$(mktemp -d)" --host 127.0.0.1 --port 14398 --synchronous full
```

Once the server is listening, run the driver in a second terminal.

```bash
/tmp/pockettsql-bench --port 14398 --password 'BenchPass123!' --label "PocketTSQL (WAL full)"
```

See the [benchmark guide](https://github.com/PocketTSQL/pockettsql/blob/main/docs/performance.md) for the Docker comparison and other platforms.
