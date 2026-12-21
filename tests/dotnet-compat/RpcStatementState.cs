using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    public static IEnumerable<object[]> RpcStateCases()
    {
        foreach (var mars in new[] { false, true })
        foreach (var prepare in new[] { false, true })
        foreach (var temporary in new[] { false, true })
        foreach (var sql in new[] {
            "SELECT 12/@p",
            "INSERT #work VALUES(@p)",
            "UPDATE #work SET v=@p WHERE v<>0",
            "SELECT CAST(@p-1 AS tinyint)" })
            yield return new object[] { mars, prepare, temporary, sql };
    }

    [Theory]
    [MemberData(nameof(RpcStateCases))]
    public async Task RpcStatementState(bool mars, bool prepare, bool temporary, string sql)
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
            var table = temporary ? "#work" : $"dbo.RpcState{Guid.NewGuid():N}";
            await Execute(client, $"CREATE TABLE {table}(v int PRIMARY KEY)");
            try
            {
                await Execute(client, $"INSERT {table} VALUES(0),(1)");
                await using var command = new SqlCommand(sql.Replace("#work", table), client);
                var p = command.Parameters.Add("@p", System.Data.SqlDbType.Int);
                if (prepare) command.Prepare();
                foreach (var n in new[] { 3, 0, 4 })
                {
                    p.Value = n;
                    try
                    {
                        await using var result = await command.ExecuteReaderAsync();
                        while (await result.ReadAsync()) events.Add(result.GetValue(0));
                        while (await result.NextResultAsync())
                            while (await result.ReadAsync()) events.Add(result.GetValue(0));
                        events.Add(("affected", result.RecordsAffected));
                    }
                    catch (SqlException failure)
                    {
                        foreach (SqlError error in failure.Errors)
                            events.Add((error.Number, error.Class, error.State));
                    }
                    await using var check = new SqlCommand(
                        $"SELECT @@ERROR, @@ROWCOUNT, @@TRANCOUNT, XACT_STATE(); SELECT v FROM {table} ORDER BY v", client);
                    await using var rows = await check.ExecuteReaderAsync();
                    Assert.True(await rows.ReadAsync());
                    events.Add((rows.GetValue(0), rows.GetValue(1), rows.GetValue(2), rows.GetValue(3)));
                    Assert.False(await rows.ReadAsync());
                    Assert.True(await rows.NextResultAsync());
                    while (await rows.ReadAsync()) events.Add(("stored", rows.GetInt32(0)));
                    Assert.False(await rows.NextResultAsync());
                }
            }
            finally
            {
                await Execute(client, $"DROP TABLE {table}");
            }
            log.WriteLine(string.Join(Environment.NewLine, events));
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
