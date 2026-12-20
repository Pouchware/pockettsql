# PocketTSQL for .NET

Start a temporary T-SQL server from a .NET 10 development environment.
The tool bundles the native server for macOS arm64, Windows x64 and Linux
x64/arm64 (glibc). It launches a local process without downloading a binary at startup.

```sh
dotnet tool install --global PocketTSQL
MSSQL_SA_PASSWORD='LocalDemo42!' pockettsql --memory --host 127.0.0.1 --port 14333
```

Keep the demo login on loopback. Run the [EF Core example](https://pockettsql.com/docs/dotnet/)
in a second terminal. Stop the server with Ctrl+C to discard the in-memory database.
Read the [compatibility guide](https://pockettsql.com/docs/compatibility/) before
moving SQL Server tests.
