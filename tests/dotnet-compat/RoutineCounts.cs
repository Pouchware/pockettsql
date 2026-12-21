using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task RoutineCounts(bool rpc)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var prefix = $"dbo.Routine{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {prefix}(id int PRIMARY KEY)");
            try
            {
                await Execute(client, $"CREATE FUNCTION {prefix}F(@i int) RETURNS int AS BEGIN RETURN @i+1 END");
                await Execute(client, $"CREATE PROCEDURE {prefix}P AS BEGIN SET NOCOUNT ON; INSERT {prefix} VALUES(2); END");
                foreach (var sql in new[]
                {
                    $"EXEC {prefix}F 1",
                    $"EXEC {prefix}P",
                    $"INSERT {prefix} VALUES(3)",
                    $"SET NOCOUNT ON; UPDATE {prefix} SET id=id",
                    $"SET NOCOUNT OFF; UPDATE {prefix} SET id=id",
                    $"DELETE FROM {prefix} WHERE id=8",
                    $"SELECT COUNT(*) FROM {prefix}"
                })
                {
                    await using var cmd = new SqlCommand(sql,client);
                    if (rpc) cmd.Parameters.Add("@unused",System.Data.SqlDbType.Int).Value = 1;
                    try
                    {
                        await using var reader = await cmd.ExecuteReaderAsync();
                        do
                        {
                            while (await reader.ReadAsync()) events.Add(reader.GetValue(0));
                        } while (await reader.NextResultAsync());
                        events.Add(("affected",reader.RecordsAffected));
                    }
                    catch (SqlException ex) { events.Add((ex.Number,ex.Class,ex.State)); }
                }
            }
            finally
            {
                await Execute(client, $"DROP PROCEDURE IF EXISTS {prefix}P");
                await Execute(client, $"DROP FUNCTION IF EXISTS {prefix}F");
                await Execute(client, $"DROP TABLE {prefix}");
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
