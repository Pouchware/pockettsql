# PocketTSQL

Run T-SQL against SQLite for local development and integration tests with SQL Server drivers.

```sh
docker run --rm -p 127.0.0.1:14333:1433 \
  -e MSSQL_SA_PASSWORD='LocalDemo42!' \
  pouchware/pockettsql:0.1.0 \
  --host 0.0.0.0 --port 1433 --memory --health-port 8080
```

From another terminal with Go sqlcmd installed, run a local query.

```sh
SQLCMDPASSWORD='LocalDemo42!' sqlcmd -S 127.0.0.1,14333 -U sa -N disable -Q 'SELECT 42'
```

The example password is for loopback tests only. The in-memory database disappears
on shutdown. For persistence use the default command and a writable volume
mounted at /data for UID 10001. Images target Linux amd64 and arm64.

[Docker guide](https://pockettsql.com/docs/docker/) · [Compatibility](https://pockettsql.com/docs/compatibility/) · [Source](https://github.com/Pouchware/pockettsql)
