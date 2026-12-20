PocketTSQL lets a SQL Server client speak TDS to a local process backed by SQLite. Microsoft SQL Server runs its own optimizer, storage engine and concurrency control. Pick the engine based on the failure you want a test to catch.

## Choose a test boundary

| Test | First choice | What to verify |
| --- | --- | --- |
| Parameter binding and query results | PocketTSQL | Values, column names and null handling |
| Execution plan and indexing | SQL Server | Actual plan, reads and latency |
| Concurrent writes and deadlocks | SQL Server | Lock order and retry behavior |
| Schema migration | Both | DDL, constraints and generated values |

## Compare one batch

Run the same setup and query on both engines with identical seed data. Add an explicit order before comparing rows. Record the driver version and compatibility level. Compare error numbers as well as the successful path.

See the [test harness](/docs/testing/) and [measured workloads](/docs/benchmarks/). Treat throughput as specific to those workloads.
