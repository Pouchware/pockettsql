using DotNet.Testcontainers.Builders;
using Microsoft.Data.SqlClient;

var password = $"Demo!{Guid.NewGuid():N}";
var image = Environment.GetEnvironmentVariable("POCKETTSQL_IMAGE") ?? "pouchware/pockettsql:0.1.0";
await using var db = new ContainerBuilder(image)
    .WithEnvironment("MSSQL_SA_PASSWORD", password)
    .WithCommand("--host", "0.0.0.0", "--port", "1433", "--memory", "--health-port", "8080")
    .WithPortBinding(1433, true)
    .WithWaitStrategy(Wait.ForUnixContainer().UntilContainerIsHealthy())
    .Build();
await db.StartAsync();
await using var conn = new SqlConnection(new SqlConnectionStringBuilder {
    DataSource = $"{db.Hostname},{db.GetMappedPublicPort(1433)}",
    InitialCatalog = "master", UserID = "sa", Password = password, Encrypt = false
}.ConnectionString);
await conn.OpenAsync();
await using var command = new SqlCommand("SELECT 42", conn);
if (Convert.ToInt32(await command.ExecuteScalarAsync()) != 42)
    throw new InvalidOperationException("Unexpected result");
Console.WriteLine("PocketTSQL returned 42");
