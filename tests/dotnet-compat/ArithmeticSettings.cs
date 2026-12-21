using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("ON","ON","ON")]
    [InlineData("ON","ON","OFF")]
    [InlineData("ON","OFF","ON")]
    [InlineData("ON","OFF","OFF")]
    [InlineData("OFF","ON","ON")]
    [InlineData("OFF","ON","OFF")]
    [InlineData("OFF","OFF","ON")]
    [InlineData("OFF","OFF","OFF")]
    public async Task ArithmeticSettings(string warnings, string abort, string ignore)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, "CREATE TABLE #ar(id int PRIMARY KEY,v int,z int)");
            try
            {
                await Execute(client, "INSERT #ar VALUES(1,2147483647,0),(2,1,1)");
                await Execute(client, $"SET ANSI_WARNINGS {warnings}; SET ARITHABORT {abort}; SET ARITHIGNORE {ignore}");
                try
                {
                    await using var literal = new SqlCommand("SELECT 10 / 0;",client);
                    events.Add(("literal",await literal.ExecuteScalarAsync()));
                }
                catch (SqlException e) { events.Add(("literal",e.Number,e.Class,e.State)); }
                foreach (var expr in new[] { "v/z", "v%z", "CAST(-2147483648 AS int) % -v", "CAST(-2147483648 AS int) / -v",
                    "CAST('-9223372036854775808' AS bigint) / -v",
                    "CAST('-9223372036854775808' AS bigint) % -v",
                    "CAST('invalid' AS int)", "CAST('9999999999999' AS int)", "v+1", "v*2", "CAST(v AS smallint)",
                    "CAST(v AS decimal(8,2))", "CAST(v AS decimal(12,2))/z", "CAST(v AS float)/z",
                    "SUM(v)", "AVG(v)", "SUM(v) OVER (ORDER BY id ROWS UNBOUNDED PRECEDING)" })
                {
                    try
                    {
                        var order = expr.StartsWith("SUM(") || expr.StartsWith("AVG(") ? "" : " ORDER BY id";
                        await using var cmd = new SqlCommand($"SELECT {expr} FROM #ar{order}",client);
                        await using var rows = await cmd.ExecuteReaderAsync();
                        while (await rows.ReadAsync())
                            events.Add((expr,System.Text.Json.JsonSerializer.Serialize(Cell(rows,0))));
                    }
                    catch (SqlException e) { events.Add((expr,e.Number,e.Class,e.State)); }
                }
                await Execute(client, "INSERT #ar VALUES(3,-1,1),(4,2,1)");
                foreach (var frame in new[] { "UNBOUNDED PRECEDING", "1 PRECEDING" })
                {
                    try
                    {
                        await using var cmd = new SqlCommand($"SELECT SUM(v) OVER (ORDER BY id ROWS {frame}) FROM #ar ORDER BY id", client);
                        await using var rows = await cmd.ExecuteReaderAsync();
                        while (await rows.ReadAsync()) events.Add((frame,rows.GetValue(0)));
                    }
                    catch (SqlException e) { events.Add((frame,e.Number,e.Class,e.State)); }
                }
            }
            finally { await Execute(client,"DROP TABLE #ar"); }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
