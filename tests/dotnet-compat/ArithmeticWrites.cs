using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("ON","ON","OFF")]
    [InlineData("ON","OFF","OFF")]
    [InlineData("OFF","ON","OFF")]
    [InlineData("OFF","OFF","OFF")]
    [InlineData("ON","ON","ON")]
    [InlineData("ON","OFF","ON")]
    [InlineData("OFF","ON","ON")]
    [InlineData("OFF","OFF","ON")]
    public async Task ArithmeticWrites(string warnings, string abort, string xact)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, "CREATE TABLE #src(id int PRIMARY KEY,v int,z int)");
            await Execute(client, "INSERT #src VALUES(1,10,2),(2,2147483647,0),(3,30,3)");
            await Execute(client, "CREATE TABLE #dst(id int PRIMARY KEY,v int NULL)");
            await Execute(client, $"SET ANSI_WARNINGS {warnings}; SET ARITHABORT {abort}; SET XACT_ABORT {xact}");
            foreach (var expr in new[] { "v/z", "v+1", "CAST(v AS smallint)" })
            foreach (var update in new[] { false, true })
            {
                await Execute(client,"DELETE FROM #dst");
                if (update) await Execute(client,"INSERT #dst SELECT id,v FROM #src");
                await Execute(client,"BEGIN TRANSACTION");
                try
                {
                    await Execute(client,"INSERT #dst VALUES(0,100)");
                    var sql = update
                        ? $"UPDATE #dst SET v={expr.Replace("z","(id-2)")} WHERE id>0"
                        : $"INSERT #dst SELECT id,{expr} FROM #src";
                    try
                    {
                        var count = await Execute(client,sql + "; INSERT #dst VALUES(4,400)");
                        events.Add((expr,update,count));
                    }
                    catch (SqlException e)
                    {
                        foreach (SqlError error in e.Errors)
                            events.Add((expr,update,error.Number,error.Class,error.State));
                    }
                    await using var snapshot = new SqlCommand("SELECT @@TRANCOUNT,XACT_STATE(); SELECT id,v FROM #dst ORDER BY id",client);
                    await using var rows = await snapshot.ExecuteReaderAsync();
                    Assert.True(await rows.ReadAsync());
                    events.Add(("state",rows.GetValue(0),rows.GetValue(1)));
                    Assert.True(await rows.NextResultAsync());
                    while (await rows.ReadAsync()) events.Add(("row",rows.GetInt32(0),rows.GetValue(1)));
                }
                finally { await Execute(client,"IF @@TRANCOUNT>0 ROLLBACK TRANSACTION"); }
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
