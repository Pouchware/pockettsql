using System.Data;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false, "procedure")]
    [InlineData(true, "procedure")]
    [InlineData(false, "parameterized")]
    [InlineData(true, "parameterized")]
    [InlineData(false, "prepared")]
    [InlineData(true, "prepared")]
    public async Task TransactionBinding(bool abort, string mode)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            var proc = "dbo.pt_bind_" + Guid.NewGuid().ToString("N");
            await Execute(client, "CREATE TABLE #effects (id int PRIMARY KEY)");
            await Execute(client, abort ? "SET XACT_ABORT ON" : "SET XACT_ABORT OFF");
            await Execute(client, $"CREATE PROCEDURE {proc} @x float AS INSERT #effects VALUES(2)");
            try
            {
                await using var command = mode == "procedure"
                    ? new SqlCommand(proc, client) { CommandType = CommandType.StoredProcedure }
                    : new SqlCommand($"EXEC {proc} @x; INSERT #effects VALUES(3)", client);
                var parameter = command.Parameters.Add("@x", SqlDbType.VarChar, 32);
                parameter.Value = "1";
                if (mode == "prepared") await command.PrepareAsync();
                foreach (var input in new[] { "1", "bad", "2", "bad" })
                {
                    parameter.Value = input;
                    await Execute(client, "DELETE FROM #effects; BEGIN TRANSACTION; INSERT #effects VALUES(1)");
                    try
                    {
                        try { events.Add((input, await command.ExecuteNonQueryAsync())); }
                        catch (SqlException ex)
                        {
                            foreach (SqlError error in ex.Errors)
                                events.Add((input, error.Number, error.Class, error.State));
                        }
                        await using var snapshot = new SqlCommand(
                            "SELECT @@TRANCOUNT, XACT_STATE(); SELECT id FROM #effects ORDER BY id", client);
                        await using var reader = await snapshot.ExecuteReaderAsync();
                        Assert.True(await reader.ReadAsync());
                        events.Add((input, reader.GetValue(0), reader.GetValue(1)));
                        Assert.True(await reader.NextResultAsync());
                        while (await reader.ReadAsync()) events.Add((input, reader.GetInt32(0)));
                    }
                    finally { await Execute(client, "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION"); }
                }
            }
            finally { await Execute(client, $"DROP PROCEDURE {proc}"); }
            log.WriteLine($"{reference} {string.Join(" | ", events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false, pooling:false), false));
    }
}
