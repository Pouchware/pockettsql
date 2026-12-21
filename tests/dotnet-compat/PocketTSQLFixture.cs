using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed class PocketTSQLServerFixture : IAsyncLifetime
{
    private Process? _proc;
    public int Port { get; private set; }

    public string ConnectionString(string db = "master", bool encrypt = true, bool pooling = true)
        => $"Server=127.0.0.1,{Port};Database={db};User Id=sa;Password=TestPass123!;Encrypt={encrypt};TrustServerCertificate=True;Pooling={pooling};Connect Timeout=10;";

    public Task InitializeAsync() => StartAsync(Environment.GetEnvironmentVariable("POCKETTSQL_TEST_DATA_DIR"));

    internal async Task CrashAsync()
    {
        if (_proc == null || _proc.HasExited)
            throw new InvalidOperationException("Expected a running, fixture-owned server.");
        _proc.Kill();
        await _proc.WaitForExitAsync().WaitAsync(TimeSpan.FromSeconds(15));
    }

    internal async Task StartAsync(string? directory)
    {
        if (directory == null && int.TryParse(Environment.GetEnvironmentVariable("POCKETTSQL_TEST_PORT"), out var envPort) && envPort > 0)
        {
            Port = envPort;
            return;
        }

        Port = GetFreeTcpPort();
        var repoRoot = FindRepoRoot();
        var binPath = ServerPath(repoRoot);
        var profile = Environment.GetEnvironmentVariable("MSSQL_ORACLE_VERSION");
        var profileArg = profile switch {
            null or "" => "",
            "2016" or "2017" or "2019" or "2022" or "2025" or "azure" => $" --sql-version {profile}",
            _ => throw new ArgumentException("Unknown oracle profile.")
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
                Arguments = $"--host 127.0.0.1 --port {Port}{profileArg}",
                WorkingDirectory = repoRoot,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            }
        };
        _proc.StartInfo.Arguments += directory == null
            ? " --memory"
            : $" --data-dir \"{directory}\" --synchronous full";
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
                await using var conn = new SqlConnection(ConnectionString(encrypt: false, pooling: false));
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

[CollectionDefinition("PocketTSQL")]
public sealed class PocketTSQLCollection : ICollectionFixture<PocketTSQLServerFixture>
{
}
