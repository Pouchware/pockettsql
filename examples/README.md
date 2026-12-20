# .NET 10 integrations

## Testcontainers

With Docker running, build the local image from the repository root and run a
throwaway database with a random host port and a per-run password.

```sh
docker build -t pockettsql:local .
POCKETTSQL_IMAGE=pockettsql:local dotnet run --project examples/testcontainers
```

The sample waits for the health check, executes SELECT 42 through
Microsoft.Data.SqlClient and removes the container on disposal.

## Aspire

Until the image is published, tag a local build as pouchware/pockettsql:0.1.0.
Copy the resource declarations into your Aspire AppHost and set the secret
parameter Parameters:sa-password with your usual local secret provider.
Add `.WithReference(db).WaitFor(server)` to the consuming project and
read ConnectionStrings:orders in that service. Use only for local tests.
