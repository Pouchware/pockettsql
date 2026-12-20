Use the SQL Server provider you already use in production. Start the [local server](/docs/quick-start/) and create a disposable console project with the .NET 10 SDK.

## Install the provider

```bash
dotnet new console -n QueryCheck -f net10.0
cd QueryCheck
dotnet add package Microsoft.EntityFrameworkCore.SqlServer --version 10.0.12
dotnet add package System.Security.Cryptography.Pkcs --version 10.0.16
```

## Execute a scalar query

Replace `Program.cs` with the following and run `dotnet run`. The interpolated argument becomes a query parameter. The demo password and disabled encryption are for loopback only.

```csharp
using Microsoft.EntityFrameworkCore;

var options = new DbContextOptionsBuilder()
    .UseSqlServer("Server=127.0.0.1,14333;Database=master;User Id=sa;Password=LocalDemo42!;Encrypt=False;")
    .Options;
await using var db = new DbContext(options);
int input = 42;
var answers = await db.Database.SqlQuery<int>($"SELECT {input} AS [Value]").ToListAsync();
if (answers.Single() != input) throw new Exception("Unexpected result");
```

## Validate your migrations

Run the same migration chain against a fresh database on each engine. Compare column types, defaults and generated values before testing your application queries. Keep a [SQL Server test stage](/compare/testcontainers/) for provider-specific behavior. See the [EF Core migration tests](https://github.com/PocketTSQL/pockettsql/tree/main/tests/dotnet-compat).
