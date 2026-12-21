using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("int", "2147483647", "1")]
    [InlineData("bigint", "9223372036854775807", "1")]
    [InlineData("money", "922337203685477.5807", "0.0001")]
    [InlineData("numeric(38,0)", "99999999999999999999999999999999999999", "1")]
    public async Task AggregateOverflow(string domain, string maximum, string unit)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE #boundary(id int PRIMARY KEY, v {domain})");
            try
            {
                await Execute(client, $"INSERT #boundary VALUES(1,{maximum}),(2,{unit}),(3,-{unit})");
                foreach (var op in new[] { "SUM", "AVG" })
                foreach (var limit in new[] { 2, 3 })
                foreach (var frame in new[] { "", " OVER (ORDER BY id ROWS UNBOUNDED PRECEDING)" })
                {
                    var key = (op,limit,frame.Length > 0);
                    var sql = $"SELECT {op}(v){frame} FROM #boundary WHERE id <= {limit}";
                    if (frame.Length > 0) sql += " ORDER BY id";
                    try
                    {
                        await using var cmd = new SqlCommand(sql, client);
                        await using var rows = await cmd.ExecuteReaderAsync();
                        while (await rows.ReadAsync())
                            events.Add((key,System.Text.Json.JsonSerializer.Serialize(Cell(rows,0))));
                    }
                    catch (SqlException e) { events.Add((key,e.Number,e.Class,e.State)); }
                }
            }
            finally { await Execute(client, "DROP TABLE #boundary"); }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
