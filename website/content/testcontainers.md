[Testcontainers for .NET](https://dotnet.testcontainers.org/modules/mssql/) manages a container lifecycle. Its SQL Server module runs Microsoft SQL Server. PocketTSQL is a database engine you can run as a child process or in a [container](/docs/docker/).

## Split your fixture

For tests that only need TDS and supported T-SQL, pass a PocketTSQL connection string into the same repository or DbContext factory. Start the process once per isolated test collection, wait for a successful query and dispose of the pool before the process.

## Keep the SQL Server cases

Use a SQL Server container for tests that depend on its query plan, lock behavior or server configuration. Run a small shared set of migrations and queries on both paths. This catches differences before you move a whole suite.

Start with the [EF Core smoke test](/docs/dotnet/) and compare the generated commands with your existing fixture.
