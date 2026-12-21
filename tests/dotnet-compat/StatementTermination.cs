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
    [InlineData("OFF","ON","ON")]
    [InlineData("OFF","OFF","ON")]
    [InlineData("ON","OFF","ON")]
    public async Task StatementTermination(string warnings, string abort, string xact)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client,"CREATE TABLE #w(id int PRIMARY KEY, v int NOT NULL)");
            await Execute(client,$"SET ANSI_WARNINGS {warnings}; SET ARITHABORT {abort}; SET XACT_ABORT {xact}");
            var proc = "pt_param_" + Guid.NewGuid().ToString("N");
            await Execute(client,$"CREATE PROCEDURE dbo.{proc} @x float AS SELECT @x");
            try
            {
                foreach (var stmt in new[] { "DECLARE @dt datetime2 = GETDATE(); EXEC dbo.{proc} @dt", "EXEC dbo.{proc} 'bad'", "SELECT 10/0", "INSERT #w VALUES(2,10/0)", "INSERT #w VALUES(1,0)",
                    "INSERT #w VALUES(2,NULL)", "INSERT #w VALUES(2,CAST('oops' AS int))", "INSERT #w VALUES(2,CAST('9999999999999' AS int))",
                    "SELECT CAST('oops' AS int)", "SELECT CAST('oops' AS date)", "SELECT CAST('oops' AS float)",
                    "SELECT CAST('oops' AS uniqueidentifier)", "SELECT CAST('oops' AS decimal(9,2))" })
                foreach (var caught in new[] { false,true })
                {
                    await Execute(client,"DELETE FROM #w");
                    await Execute(client,"BEGIN TRANSACTION");
                    try
                    {
                        await Execute(client,"INSERT #w VALUES(1,1)");
                        var batch = stmt.Replace("{proc}", proc) + "; INSERT #w VALUES(3,3);";
                        if (caught) batch = $"BEGIN TRY {batch} END TRY BEGIN CATCH SELECT ERROR_NUMBER(),@@TRANCOUNT,XACT_STATE(); END CATCH";
                        var key = (stmt,caught);
                        try
                        {
                            await using var cmd = new SqlCommand(batch,client);
                            await using var rows = await cmd.ExecuteReaderAsync();
                            do
                            {
                                while (await rows.ReadAsync())
                                {
                                    events.Add((key, rows.FieldCount));
                                    for (var col = 0; col < rows.FieldCount; ++col)
                                        events.Add((key, col, rows.GetDataTypeName(col), rows.GetValue(col)));
                                }
                            } while (await rows.NextResultAsync());
                        }
                        catch (SqlException e)
                        {
                            foreach (SqlError error in e.Errors) events.Add((key,error.Number,error.Class,error.State));
                        }
                        await using var snapshot = new SqlCommand("SELECT @@TRANCOUNT,XACT_STATE(); SELECT id, v FROM #w ORDER BY id",client);
                        await using var state = await snapshot.ExecuteReaderAsync();
                        Assert.True(await state.ReadAsync());
                        var tx = (state.GetValue(0),state.GetValue(1));
                        Assert.True(await state.NextResultAsync());
                        events.Add((key,tx));
                        while (await state.ReadAsync())
                            events.Add((key, state.GetInt32(0), state.GetInt32(1)));
                    }
                    finally { await Execute(client,"IF @@TRANCOUNT>0 ROLLBACK TRANSACTION"); }
                }
            }
            finally { await Execute(client,$"DROP PROCEDURE dbo.{proc}"); }
            log.WriteLine($"{reference} {string.Join(" | ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
