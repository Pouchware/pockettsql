Start from the repository root. All examples use a local demo password. Keep the listener on loopback for these examples.

## In memory

```bash
MSSQL_SA_PASSWORD='LocalDemo42!' cargo run --locked -p pockettsql-server -- \
  --host 127.0.0.1 --port 14333 --memory
```

Connections to this server share the in-memory instance until the process exits. To isolate parallel test runs, give each instance its own port.

## On disk

Stop the previous server before reusing its port.

```bash
MSSQL_SA_PASSWORD='LocalDemo42!' cargo run --locked -p pockettsql-server -- \
  --host 127.0.0.1 --port 14333 --data-dir ./data \
  --sql-version 2022 --synchronous full
```

Restart with the same directory to reopen your databases. The default `normal` mode can lose recent commits after a power failure. Use `full` to synchronize the write-ahead log on each commit.

## Docker

Build the image from the repository root. This example publishes the container port only on the local machine.

```bash
docker build -t pockettsql .
docker run --rm -p 127.0.0.1:14333:1433 -e MSSQL_SA_PASSWORD='LocalDemo42!' \
  pockettsql --host 0.0.0.0 --port 1433 --memory --health-port 8080
```

## Server options

| Flag | Purpose |
| --- | --- |
| `--port` | TCP listener, default 1433 |
| `--memory` | Discard databases on shutdown |
| `--data-dir` | Store database files, default ./data |
| `--sql-version` | Set the [SQL Server profile](/docs/compatibility/) |
| `--health-port` | Enable HTTP health endpoints |
| `--max-connections` | Limit simultaneous connections |

For remote access, set unique credentials and configure a certificate with `--tls-cert`, `--tls-key` and `--require-tls`. Check your build for additional options.

```bash
cargo run --locked -p pockettsql-server -- --help
```
