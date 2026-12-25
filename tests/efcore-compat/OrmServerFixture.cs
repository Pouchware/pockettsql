using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;
using Xunit.Abstractions;

namespace EfCoreCompat;

public sealed class OrmServerFixture : IAsyncLifetime
{
    private Process? _proc;
    public int Port { get; private set; }
    private bool _referenceVerified;

    public string PocketConnectionString(string db = "master", bool encrypt = false, bool pooling = false)
        => $"Server=127.0.0.1,{Port};Database={db};User Id=sa;Password=TestPass123!;Encrypt={encrypt};TrustServerCertificate=True;Pooling={pooling};Connect Timeout=15;";

    public string? ReferenceConnectionString(string db = "master", bool pooling = false)
    {
        var address = Environment.GetEnvironmentVariable("MSSQL_ORACLE_TYPED_ADDR");
        if (string.IsNullOrEmpty(address))
        {
            Assert.NotEqual("1", Environment.GetEnvironmentVariable("MSSQL_ORACLE_REQUIRED"));
            return null;
        }
        return new SqlConnectionStringBuilder
        {
            DataSource = address,
            UserID = "sa",
            InitialCatalog = db,
            Pooling = pooling,
            Password = Environment.GetEnvironmentVariable("MSSQL_ORACLE_PASSWORD")
                ?? throw new InvalidOperationException("Missing MSSQL_ORACLE_PASSWORD"),
            Encrypt = true,
            TrustServerCertificate = true,
            ConnectTimeout = 15,
        }.ConnectionString;
    }

    public async Task InitializeAsync()
    {
        var directory = Environment.GetEnvironmentVariable("POCKETTSQL_TEST_DATA_DIR");
        if (directory == null && int.TryParse(Environment.GetEnvironmentVariable("POCKETTSQL_TEST_PORT"), out var envPort) && envPort > 0)
        {
            Port = envPort;
            return;
        }

        Port = GetFreeTcpPort();
        var repoRoot = FindRepoRoot();
        var binPath = ServerPath(repoRoot);
        var profile = Environment.GetEnvironmentVariable("MSSQL_ORACLE_VERSION");
        var profileArg = profile switch
        {
            null or "" => "",
            "2016" or "2017" or "2019" or "2022" or "2025" or "azure" => $" --sql-version {profile}",
            _ => throw new ArgumentException($"Unknown oracle profile: {profile}")
        };
        if (!File.Exists(binPath))
        {
            throw new InvalidOperationException($"pockettsql-server binary not found at {binPath}. Run 'cargo build --bin pockettsql-server' first.");
        }

        _proc = new Process
        {
            StartInfo = new ProcessStartInfo
            {
                FileName = binPath,
                Arguments = $"--host 127.0.0.1 --port {Port}{profileArg}" +
                    (directory == null ? " --memory" : $" --data-dir \"{directory}\" --synchronous full"),
                WorkingDirectory = repoRoot,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            }
        };
        _proc.Start();

        var deadline = DateTime.UtcNow.AddSeconds(15);
        Exception? lastErr = null;
        while (DateTime.UtcNow < deadline)
        {
            if (_proc.HasExited)
            {
                var err = await _proc.StandardError.ReadToEndAsync();
                throw new InvalidOperationException($"pockettsql-server exited prematurely: {err}");
            }
            try
            {
                await using var conn = new SqlConnection(PocketConnectionString());
                await conn.OpenAsync();
                return;
            }
            catch (Exception ex)
            {
                lastErr = ex;
                await Task.Delay(100);
            }
        }
        throw new TimeoutException($"Timed out waiting for pockettsql-server on port {Port}: {lastErr}");
    }

    public async Task DisposeAsync()
    {
        if (_proc is not null && !_proc.HasExited)
        {
            try
            {
                _proc.Kill(entireProcessTree: true);
                await _proc.WaitForExitAsync();
            }
            catch
            {
                // best effort
            }
        }
        _proc?.Dispose();
    }

    private async Task EnsureReferenceVerifiedAsync(SqlConnection master)
    {
        if (_referenceVerified) return;
        var expectedVersion = Environment.GetEnvironmentVariable("MSSQL_ORACLE_VERSION") switch
        {
            "2016" => 13,
            "2017" => 14,
            "2019" => 15,
            "2022" or null or "" => 16,
            "2025" => 17,
            var other => throw new InvalidOperationException($"Unknown MSSQL_ORACLE_VERSION: {other}")
        };
        await using var cmd = new SqlCommand("SELECT CAST(SERVERPROPERTY('ProductMajorVersion') AS INT)", master);
        var actual = Convert.ToInt32(await cmd.ExecuteScalarAsync());
        Assert.Equal(expectedVersion, actual);
        _referenceVerified = true;
    }

    /// <summary>
    /// Executes the exact same workload against an isolated database on PocketTSQL and
    /// (when MSSQL_ORACLE_TYPED_ADDR is configured) against live SQL Server 2022,
    /// asserting identical structured results on both engines.
    /// </summary>
    public async Task<T> RunDualAsync<T>(
        string prefix,
        Func<string, bool, Task<T>> workload,
        ITestOutputHelper? log = null)
    {
        var pocketResult = await RunIsolatedAsync(
            prefix,
            PocketConnectionString("master"),
            db => PocketConnectionString(db),
            isReference: false,
            workload);

        if (ReferenceConnectionString("master") is string refMaster)
        {
            var refResult = await RunIsolatedAsync(
                prefix,
                refMaster,
                db => ReferenceConnectionString(db)!,
                isReference: true,
                workload);

            var jsonOpts = new JsonSerializerOptions { WriteIndented = true };
            var refJson = JsonSerializer.Serialize(refResult, jsonOpts);
            var pocketJson = JsonSerializer.Serialize(pocketResult, jsonOpts);
            if (refJson != pocketJson)
            {
                log?.WriteLine($"=== SQL Server 2022 ===\n{refJson}\n=== PocketTSQL ===\n{pocketJson}");
            }
            Assert.Equal(refJson, pocketJson);
        }

        return pocketResult;
    }

    private async Task<T> RunIsolatedAsync<T>(
        string prefix,
        string masterConnStr,
        Func<string, string> dbConnStrFactory,
        bool isReference,
        Func<string, bool, Task<T>> workload)
    {
        var db = $"{prefix}_{Guid.NewGuid():N}";
        await using var master = new SqlConnection(masterConnStr);
        await master.OpenAsync();
        if (isReference)
        {
            await EnsureReferenceVerifiedAsync(master);
        }

        await using (var createCmd = new SqlCommand($"CREATE DATABASE [{db}]", master))
        {
            await createCmd.ExecuteNonQueryAsync();
        }

        try
        {
            return await workload(dbConnStrFactory(db), isReference);
        }
        finally
        {
            SqlConnection.ClearAllPools();
            for (int attempt = 0; ; attempt++)
            {
                try
                {
                    var dropSql = isReference
                        ? $"IF DB_ID(N'{db}') IS NOT NULL BEGIN ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}]; END"
                        : $"IF DB_ID(N'{db}') IS NOT NULL DROP DATABASE [{db}]";
                    await using var dropCmd = new SqlCommand(dropSql, master);
                    await dropCmd.ExecuteNonQueryAsync();
                    break;
                }
                catch (SqlException e) when ((e.Number == 3702 || e.Number == 5061) && attempt < 5)
                {
                    await Task.Delay(50 << attempt);
                }
            }
        }
    }

    private static int GetFreeTcpPort()
    {
        using var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        return ((IPEndPoint)listener.LocalEndpoint).Port;
    }

    internal static string ServerPath(string repoRoot)
    {
        var target = Environment.GetEnvironmentVariable("CARGO_TARGET_DIR") ?? "target";
        var exeName = OperatingSystem.IsWindows() ? "pockettsql-server.exe" : "pockettsql-server";
        return Path.Combine(repoRoot, target, "debug", exeName);
    }

    internal static string FindRepoRoot()
    {
        var dir = new DirectoryInfo(AppContext.BaseDirectory);
        while (dir is not null)
        {
            if (File.Exists(Path.Combine(dir.FullName, "Cargo.toml")) &&
                Directory.Exists(Path.Combine(dir.FullName, "crates")))
            {
                return dir.FullName;
            }
            dir = dir.Parent;
        }
        return Path.GetFullPath(Path.Combine(AppContext.BaseDirectory, "..", "..", "..", "..", ".."));
    }
}

[CollectionDefinition("OrmCompat")]
public sealed class OrmCompatCollection : ICollectionFixture<OrmServerFixture>
{
}
