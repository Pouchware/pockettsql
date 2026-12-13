using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using System.Text.Json;
using Dapper;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed class RaftHaTests
{
    private static int GetFreePort()
    {
        using var l = new TcpListener(IPAddress.Loopback, 0);
        l.Start();
        return ((IPEndPoint)l.LocalEndpoint).Port;
    }

    private static string FindRepoRoot()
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

    private static string ConnStr(int port, string db = "master")
        => $"Server=127.0.0.1,{port};Database={db};User Id=sa;Password=HaTest!2026;Encrypt=false;TrustServerCertificate=True;Pooling=false;Connect Timeout=10;";

    [Fact]
    public async Task ThreeNode_Raft_Cluster_Replicates_SqlClient_And_Dapper_Rpc_Writes_And_Fails_Over()
    {
        var repoRoot = FindRepoRoot();
        var exeName = OperatingSystem.IsWindows() ? "pockettsql-server.exe" : "pockettsql-server";
        var binPath = Path.Combine(repoRoot, "target", "debug", exeName);
        if (!File.Exists(binPath))
        {
            throw new InvalidOperationException($"pockettsql-server binary missing at {binPath}");
        }

        var baseDir = Path.Combine(Path.GetTempPath(), $"pockettsql_dotnet_raft_{Guid.NewGuid():N}");
        Directory.CreateDirectory(baseDir);

        var tdsPorts = new[] { GetFreePort(), GetFreePort(), GetFreePort() };
        var healthPorts = new[] { GetFreePort(), GetFreePort(), GetFreePort() };
        var repPorts = new[] { GetFreePort(), GetFreePort(), GetFreePort() };
        var procs = new List<Process?>();
        using var http = new HttpClient { Timeout = TimeSpan.FromSeconds(2) };

        try
        {
            for (int i = 0; i < 3; i++)
            {
                int id = i + 1;
                var peers = string.Join(",", Enumerable.Range(0, 3)
                    .Where(j => j != i)
                    .Select(j => $"{j + 1}=127.0.0.1:{repPorts[j]}"));
                var dataDir = Path.Combine(baseDir, $"node_{id}");
                var p = Process.Start(new ProcessStartInfo
                {
                    FileName = binPath,
                    Arguments = $"--host 127.0.0.1 --port {tdsPorts[i]} --health-port {healthPorts[i]} --data-dir \"{dataDir}\" --sa-password HaTest!2026 --wal-checkpoint-secs 0 --cluster-node-id {id} --replication-port {repPorts[i]} --cluster-peers \"{peers}\"",
                    WorkingDirectory = repoRoot,
                    RedirectStandardOutput = true,
                    RedirectStandardError = true,
                    UseShellExecute = false,
                    CreateNoWindow = true,
                });
                procs.Add(p);
            }

            int leaderIdx = -1;
            var deadline = DateTime.UtcNow.AddSeconds(15);
            while (DateTime.UtcNow < deadline && leaderIdx < 0)
            {
                for (int i = 0; i < 3; i++)
                {
                    try
                    {
                        var json = await http.GetStringAsync($"http://127.0.0.1:{healthPorts[i]}/healthz");
                        using var doc = JsonDocument.Parse(json);
                        if (doc.RootElement.TryGetProperty("cluster_is_leader", out var prop) &&
                            prop.ValueKind == JsonValueKind.True)
                        {
                            leaderIdx = i;
                            break;
                        }
                    }
                    catch
                    {
                        // node still starting
                    }
                }
                if (leaderIdx < 0) await Task.Delay(100);
            }
            Assert.True(leaderIdx >= 0, "Expected 3-node Raft cluster to elect a leader");

            // 1. Write via SqlClient + Dapper parameterized RPC on Leader
            await using (var leaderConn = new SqlConnection(ConnStr(tdsPorts[leaderIdx], "master")))
            {
                await leaderConn.OpenAsync();
                await leaderConn.ExecuteAsync("CREATE DATABASE DotnetHaDb;");
                await leaderConn.ExecuteAsync("USE DotnetHaDb; CREATE TABLE dbo.Ledger (Id INT PRIMARY KEY, Note NVARCHAR(100) NOT NULL);");
                await leaderConn.ExecuteAsync("INSERT INTO dbo.Ledger (Id, Note) VALUES (@id, @note);", new { id = 1, note = "ViaDapperRpc" });
            }

            // 2. Verify Follower sees replicated row AND rejects RPC write with SQL Error 3906
            int followerIdx = (leaderIdx + 1) % 3;
            await using (var followerConn = new SqlConnection(ConnStr(tdsPorts[followerIdx], "DotnetHaDb")))
            {
                await followerConn.OpenAsync();
                var note = await followerConn.QuerySingleAsync<string>("SELECT Note FROM dbo.Ledger WHERE Id = @id;", new { id = 1 });
                Assert.Equal("ViaDapperRpc", note);

                var ex = await Assert.ThrowsAsync<SqlException>(async () =>
                    await followerConn.ExecuteAsync("INSERT INTO dbo.Ledger (Id, Note) VALUES (@id, @note);", new { id = 2, note = "ShouldFail" }));
                Assert.Contains(ex.Errors.Cast<SqlError>(), e => e.Number == 3906);
            }

            // 3. Kill Leader -> surviving 2 nodes elect a new Leader and replicate parameterized write
            procs[leaderIdx]?.Kill(entireProcessTree: true);
            procs[leaderIdx]?.WaitForExit(3000);
            procs[leaderIdx] = null;

            int newLeaderIdx = -1;
            var fDeadline = DateTime.UtcNow.AddSeconds(10);
            while (DateTime.UtcNow < fDeadline && newLeaderIdx < 0)
            {
                for (int i = 0; i < 3; i++)
                {
                    if (procs[i] is null) continue;
                    try
                    {
                        var json = await http.GetStringAsync($"http://127.0.0.1:{healthPorts[i]}/healthz");
                        using var doc = JsonDocument.Parse(json);
                        if (doc.RootElement.TryGetProperty("cluster_is_leader", out var prop) &&
                            prop.ValueKind == JsonValueKind.True)
                        {
                            newLeaderIdx = i;
                            break;
                        }
                    }
                    catch
                    {
                        // retry
                    }
                }
                if (newLeaderIdx < 0) await Task.Delay(100);
            }
            Assert.True(newLeaderIdx >= 0 && newLeaderIdx != leaderIdx, "Surviving Raft nodes did not elect a new leader");

            await using (var newLeaderConn = new SqlConnection(ConnStr(tdsPorts[newLeaderIdx], "DotnetHaDb")))
            {
                await newLeaderConn.OpenAsync();
                await newLeaderConn.ExecuteAsync("INSERT INTO dbo.Ledger (Id, Note) VALUES (@id, @note);", new { id = 2, note = "PostFailoverRpc" });
            }

            int remainingFollower = Enumerable.Range(0, 3).First(i => i != leaderIdx && i != newLeaderIdx);
            await using (var remConn = new SqlConnection(ConnStr(tdsPorts[remainingFollower], "DotnetHaDb")))
            {
                await remConn.OpenAsync();
                var count = await remConn.QuerySingleAsync<int>("SELECT COUNT(*) FROM dbo.Ledger;");
                Assert.Equal(2, count);
            }
        }
        finally
        {
            foreach (var p in procs)
            {
                if (p is not null && !p.HasExited)
                {
                    try { p.Kill(entireProcessTree: true); p.WaitForExit(2000); } catch { }
                }
                p?.Dispose();
            }
            try { Directory.Delete(baseDir, true); } catch { }
        }
    }
}
