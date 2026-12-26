Use the published Docker image when your test runner already manages containers. If you want to avoid Docker, run the [native server](/docs/quick-start/).

## Run the image

Start the multi-arch (`linux/amd64`, `linux/arm64`) image from Docker Hub (or `ghcr.io/pouchware/pockettsql:0.1.0`):

```bash
docker run --rm -d --name pockettsql-demo \
  -p 127.0.0.1:14333:1433 \
  -e MSSQL_SA_PASSWORD='LocalDemo42!' \
  pouchware/pockettsql:0.1.0 --host 0.0.0.0 --port 1433 --memory --health-port 8080
```

To build a local image from a repository checkout instead, run `docker build -t pockettsql:local .` and replace the image name above with `pockettsql:local`.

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
