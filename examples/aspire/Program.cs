using Aspire.Hosting;
using Aspire.Hosting.ApplicationModel;

var builder = DistributedApplication.CreateBuilder(args);
var password = builder.AddParameter("sa-password", secret: true);
var server = builder.AddContainer("pockettsql", "pouchware/pockettsql", "0.1.0")
    .WithEnvironment("MSSQL_SA_PASSWORD", password)
    .WithEndpoint(targetPort: 1433, name: "tds")
    .WithHttpEndpoint(targetPort: 8080, name: "health")
    .WithHttpHealthCheck("/healthz", endpointName: "health")
    .WithArgs("--host", "0.0.0.0", "--memory", "--health-port", "8080");
var tds = server.GetEndpoint("tds");
var db = builder.AddConnectionString("orders",
    ReferenceExpression.Create($"Server={tds.Property(EndpointProperty.Host)},{tds.Property(EndpointProperty.Port)};Database=master;User ID=sa;Password={password};Encrypt=False"));
// Add .WithReference(db).WaitFor(server) to the application that consumes orders.
builder.Build().Run();
