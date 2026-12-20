The [quick start](/docs/quick-start/) uses a local TDS listener at `127.0.0.1:14333`. These examples use its temporary credentials and disable encryption for loopback testing only.

## Go sqlcmd

```bash
SQLCMDPASSWORD='LocalDemo42!' sqlcmd -S 127.0.0.1,14333 -U sa -N disable -Q "SELECT DB_NAME()"
```

A fresh instance returns `master`. The Go version of sqlcmd uses different encryption flags from the ODBC version.

## .NET

Use this connection string with Microsoft.Data.SqlClient, Dapper or the SQL Server provider for EF Core.

```text
Server=127.0.0.1,14333;Database=master;User Id=sa;Password=LocalDemo42!;Encrypt=False;
```

For a console application with Microsoft.Data.SqlClient installed, try this minimal query.

```csharp
using Microsoft.Data.SqlClient;

await using var db = new SqlConnection(
    "Server=127.0.0.1,14333;Database=master;User Id=sa;Password=LocalDemo42!;Encrypt=False;");
await db.OpenAsync();
await using var cmd = new SqlCommand("SELECT DB_NAME()", db);
Console.WriteLine(await cmd.ExecuteScalarAsync());
```

## Node.js

Install `mssql` with npm and run this example as an ES module.

```javascript
import sql from 'mssql'
const pool = await sql.connect({
  server: '127.0.0.1', port: 14333, database: 'master',
  user: 'sa', password: 'LocalDemo42!', options: { encrypt: false }
})
try {
  const { recordset } = await pool.query('SELECT DB_NAME() AS db')
  console.log(recordset)
} finally {
  await pool.close()
}
```

## Integration examples

- [Run a parameterized query through EF Core](/docs/dotnet/)
- [Bind an integer with Node.js and mssql](/docs/nodejs/)
- [Connect from Python with python-tds](/docs/python/)

## Troubleshooting

- **Connection refused** — Wait for the server to report that it is listening. Match the client port to `--port`.
- **Login failed** — Confirm that you supplied the same password to the client and server.
- **Missing database** — Check whether the server restarted in memory or with a different data directory.
