Use the repository Dockerfile when your test runner already manages containers. If you want to avoid Docker, run the [native server](/docs/quick-start/).

## Build the image

From the root of a PocketTSQL checkout, build the server and migration tool into a local image.

```bash
docker build -t pockettsql:local .
docker run --rm -d --name pockettsql-demo \
  -p 127.0.0.1:14333:1433 \
  -e MSSQL_SA_PASSWORD='LocalDemo42!' \
  pockettsql:local --host 0.0.0.0 --port 1433 --memory --health-port 8080
```

The listener binds inside the container. The port mapping restricts database access to the host loopback interface. Use these credentials only for a temporary local test.

## Verify readiness

```bash
docker inspect --format '{{.State.Health.Status}}' pockettsql-demo
```

Wait for `healthy`, then use Go sqlcmd on the host.

```bash
SQLCMDPASSWORD='LocalDemo42!' sqlcmd -S 127.0.0.1,14333 -U sa -N disable -Q "SELECT DB_NAME()"
```

Expect `master`. If the health check fails, inspect `docker logs pockettsql-demo` before removing the container.

## Shut down

Run `docker stop pockettsql-demo`. The in-memory instance disappears. To persist data, replace `--memory` with `--data-dir /data` and mount a writable volume at `/data` for container user 10001.
