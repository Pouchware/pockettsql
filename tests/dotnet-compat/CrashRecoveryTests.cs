using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed class CrashRecoveryTests
{
    private static async Task WithServer(string directory, Func<SqlConnection, Task> action)
    {
        var server = new PocketTSQLServerFixture();
        try
        {
            // A persistent fixture always starts a child, even if the environment
            // supplies an external test port. Never terminate an external server.
            await server.StartAsync(directory);
            await using var conn = new SqlConnection(server.ConnectionString(encrypt:false, pooling:false));
            await conn.OpenAsync();
            await action(conn);
            await server.CrashAsync();
        }
        finally
        {
            await server.DisposeAsync();
        }
    }

    private static async Task Execute(SqlConnection conn, string sql)
    {
        await using var command = new SqlCommand(sql, conn);
        await command.ExecuteNonQueryAsync();
    }

    private static async Task<int[]> Snapshot(SqlConnection conn)
    {
        await using var command = new SqlCommand("SELECT Id, Amount FROM Journal ORDER BY Id", conn);
        await using var reader = await command.ExecuteReaderAsync();
        var result = new List<int>();
        while (await reader.ReadAsync())
        {
            result.Add(reader.GetInt32(0));
            result.Add(reader.GetInt32(1));
        }
        return result.ToArray();
    }

    [Fact]
    public async Task AcknowledgedCommitSurvivesAndOpenWritesDisappear()
    {
        var directory = Directory.CreateTempSubdirectory("pockettsql-recovery-");
        try
        {
            await WithServer(directory.FullName, async conn => {
                await Execute(conn, """
                    CREATE TABLE Journal(Id INT PRIMARY KEY, Amount INT NOT NULL);
                    BEGIN TRAN;
                    INSERT Journal VALUES (1,100),(2,-100);
                    COMMIT;
                    BEGIN TRAN;
                    UPDATE Journal SET Amount=Amount+1;
                    INSERT Journal VALUES (3,777);
                    """);
                Assert.Equal(new[] {1,101,2,-99,3,777}, await Snapshot(conn));
            });
            await WithServer(directory.FullName, async conn => {
                Assert.Equal(new[] {1,100,2,-100}, await Snapshot(conn));
                await Execute(conn, "BEGIN TRAN; UPDATE Journal SET Amount=Amount*2; COMMIT");
            });
            await WithServer(directory.FullName, async conn => {
                Assert.Equal(new[] {1,200,2,-200}, await Snapshot(conn));
            });
        }
        finally
        {
            DeleteDirectoryWithRetry(directory);
        }
    }

    private static void DeleteDirectoryWithRetry(DirectoryInfo directory)
    {
        for (var attempt = 0; attempt < 25; attempt++)
        {
            try
            {
                if (!directory.Exists)
                {
                    return;
                }
                directory.Delete(recursive: true);
                return;
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                Thread.Sleep(100);
            }
        }
        try
        {
            if (directory.Exists)
            {
                directory.Delete(recursive: true);
            }
        }
        catch
        {
            // Best effort: Windows NTFS/Defender may still be releasing handles
            // briefly after the child server is terminated via TerminateProcess.
        }
    }
}
