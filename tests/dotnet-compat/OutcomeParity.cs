using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task BidirectionalWriteOutcomes()
    {
        async Task<List<(string outcome, string rows, int depth, int state)>> Run(SqlConnection conn)
        {
            await Execute(conn, "CREATE TABLE #checks(k int PRIMARY KEY, v tinyint NOT NULL)");
            var results = new List<(string, string, int, int)>();
            foreach (var sql in new[] {
                "INSERT #checks VALUES(1,255)",
                "INSERT #checks VALUES(2,0),(1,1)",
                "INSERT #checks VALUES(3,256)",
                "INSERT #checks VALUES(4,NULL)",
                "BEGIN TRANSACTION",
                "INSERT #checks VALUES(5,0)",
                "ROLLBACK TRANSACTION",
                "INSERT #checks VALUES(5,42)",
                "UPDATE #checks SET v=NULL WHERE k=5",
                "UPDATE #checks SET k=1 WHERE k=5",
                "UPDATE #checks SET v=254 WHERE k=1",
                "DELETE FROM #checks WHERE k=5"
            })
            {
                string outcome;
                try
                {
                    await using var cmd = new SqlCommand(sql, conn);
                    outcome = $"ok {await cmd.ExecuteNonQueryAsync()}";
                }
                catch (SqlException ex)
                {
                    outcome = string.Join(",", ex.Errors.Cast<SqlError>()
                        .Select(e => $"{e.Number}/{e.Class}/{e.State}"));
                }
                await using var check = new SqlCommand(
                    "SELECT @@TRANCOUNT, XACT_STATE(); SELECT k,v FROM #checks ORDER BY k", conn);
                await using var reader = await check.ExecuteReaderAsync();
                Assert.True(await reader.ReadAsync());
                int depth = reader.GetInt32(0), state = reader.GetInt16(1);
                Assert.True(await reader.NextResultAsync());
                var rows = new List<(int, byte)>();
                while (await reader.ReadAsync()) rows.Add((reader.GetInt32(0), reader.GetByte(1)));
                results.Add((outcome, System.Text.Json.JsonSerializer.Serialize(
                    rows.Select(r => new { k = r.Item1, v = r.Item2 })), depth, state));
            }
            return results;
        }

        var cs = ReferenceConnection();
        if (cs == null) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        var expected = await Run(reference);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await Run(local);
        for (int i = 0; i < expected.Count; i++)
        {
            var referenceOk = expected[i].outcome.StartsWith("ok");
            var localOk = actual[i].outcome.StartsWith("ok");
            var verdict = referenceOk != localOk ? (localOk ? "false pass" : "false failure")
                : expected[i] == actual[i] ? "match" : "outcome or state mismatch";
            log.WriteLine($"step {i+1} {verdict} SQL Server {expected[i]} PocketTSQL {actual[i]}");
        }
        Assert.Equal(expected, actual);
    }
}
