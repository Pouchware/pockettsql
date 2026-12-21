using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false, "SELECT 1/0")]
    [InlineData(true, "SELECT 1/0")]
    [InlineData(false, "INSERT #errors VALUES(1)")]
    [InlineData(true, "INSERT #errors VALUES(1)")]
    [InlineData(false, "SELECT * FROM #missing")]
    [InlineData(true, "SELECT * FROM #missing")]
    [InlineData(false, "RAISERROR('probe',16,7)")]
    [InlineData(true, "RAISERROR('probe',16,7)")]
    [InlineData(false, "SELECT * FROM dbo.PocketMissingObject9001")]
    [InlineData(true, "SELECT * FROM dbo.PocketMissingObject9001")]
    [InlineData(false, "SELECT missing FROM #errors")]
    [InlineData(true, "SELECT missing FROM #errors")]
    [InlineData(false, "SELECT CAST(2147483648 AS int)")]
    [InlineData(true, "SELECT CAST(2147483648 AS int)")]
    [InlineData(false, "SELECT CAST('no' AS int)")]
    [InlineData(true, "SELECT CAST('no' AS int)")]
    [InlineData(false, "SELECT 1/(v-1) FROM #errors")]
    [InlineData(true, "SELECT 1/(v-1) FROM #errors")]
    [InlineData(false, "INSERT #errors VALUES(3),(1)")]
    [InlineData(true, "INSERT #errors VALUES(3),(1)")]
    [InlineData(false, "THROW 50123, 'probe', 4")]
    [InlineData(true, "THROW 50123, 'probe', 4")]
    [InlineData(false, "INSERT #errors VALUES(3,4)")]
    [InlineData(true, "INSERT #errors VALUES(3,4)")]
    [InlineData(false, "INSERT #errors VALUES(NULL)")]
    [InlineData(true, "INSERT #errors VALUES(NULL)")]
    [InlineData(false, "INSERT #errors VALUES('no')")]
    [InlineData(true, "INSERT #errors VALUES('no')")]
    [InlineData(false, "SELECT 1/(v-2) FROM #errors ORDER BY v")]
    [InlineData(true, "SELECT 1/(v-2) FROM #errors ORDER BY v")]
    [InlineData(false, "SELECT CAST(1 AS date)")]
    [InlineData(true, "SELECT CAST(1 AS date)")]
    [InlineData(false, "UPDATE #errors SET v=1 WHERE v=2")]
    [InlineData(true, "UPDATE #errors SET v=1 WHERE v=2")]
    [InlineData(false, "SELECT * FROM ##PocketMissingGlobal9001")]
    [InlineData(true, "SELECT * FROM ##PocketMissingGlobal9001")]
    [InlineData(false, "INSERT #errors SELECT 'no'")]
    [InlineData(false, "INSERT #errors SELECT CONCAT('x',v) FROM #errors")]
    [InlineData(false, "UPDATE #errors SET v='no'")]
    [InlineData(false, "UPDATE #errors SET v=CONCAT('x',v)")]
    [InlineData(false, "INSERT #errors VALUES(3),('no')")]
    [InlineData(false, "INSERT #errors VALUES(CAST('no' AS int))")]
    public async Task MarsErrors(bool mars, string sql)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(new SqlConnectionStringBuilder(connectionString)
                { MultipleActiveResultSets = mars, Pooling = false }.ConnectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, "CREATE TABLE #errors(v int PRIMARY KEY); INSERT #errors VALUES(1),(2)");
            var failure = await Assert.ThrowsAsync<SqlException>(async () => { await Execute(client, sql); });
            foreach (SqlError error in failure.Errors)
                events.Add((error.Number, error.Class, error.State));
            for (var i = 0; i < 2; i++)
            {
                await using var command = new SqlCommand(
                    "SELECT @@ERROR, @@ROWCOUNT, @@TRANCOUNT, XACT_STATE(), (SELECT COUNT(*) FROM #errors)", client);
                await using var row = await command.ExecuteReaderAsync();
                Assert.True(await row.ReadAsync());
                events.Add((row.GetValue(0), row.GetValue(1), row.GetValue(2), row.GetValue(3), row.GetValue(4)));
                Assert.False(await row.ReadAsync());
            }
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
