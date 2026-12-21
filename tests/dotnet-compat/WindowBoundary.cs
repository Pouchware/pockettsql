using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("int", "2147483647")]
    [InlineData("bigint", "9223372036854775807")]
    [InlineData("money", "922337203685477.5807")]
    [InlineData("decimal(38,6)", "99999999999999999999999999999999.999999")]
    public async Task WindowBoundary(string domain, string maximum)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE #frame(id int PRIMARY KEY, v {domain})");
            try
            {
                foreach (var values in new[] {
                    $"-1,{maximum},1,-1", $"1,-1,{maximum},1", $"{maximum},-1,1,1",
                    $"-1,1,{maximum},-1", $"NULL,{maximum},-1,1"
                })
                {
                    await Execute(client, "DELETE FROM #frame");
                    var inserts = values.Split(',').Select((v,i) => $"({i+1},{v})");
                    await Execute(client, $"INSERT #frame VALUES {string.Join(",",inserts)}");
                    foreach (var op in new[] { "SUM", "AVG" })
                    foreach (var frame in new[] { "2 PRECEDING AND CURRENT ROW", "1 PRECEDING AND 1 FOLLOWING", "CURRENT ROW AND 2 FOLLOWING" })
                    {
                        var key = (values,op,frame);
                        try
                        {
                            var sql = $"SELECT id,{op}(v) OVER (ORDER BY id ROWS BETWEEN {frame}) FROM #frame ORDER BY id";
                            await using var cmd = new SqlCommand(sql,client);
                            await using var rows = await cmd.ExecuteReaderAsync();
                            while (await rows.ReadAsync())
                                events.Add((key,rows.GetInt32(0),System.Text.Json.JsonSerializer.Serialize(Cell(rows,1))));
                        }
                        catch (SqlException e) { events.Add((key,e.Number,e.Class,e.State)); }
                    }
                }
            }
            finally { await Execute(client,"DROP TABLE #frame"); }
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
