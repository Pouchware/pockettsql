using System.Data;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("int", "42")]
    [InlineData("bigint", "2147483648")]
    [InlineData("bigint", "-2147483649")]
    [InlineData("int", "NULL")]
    [InlineData("varchar(8)", "'bad'")]
    [InlineData("decimal(8,2)", "1.75")]
    public async Task NativeReturnStatus(string type, string expression)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var prefix = $"dbo.Status{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            try
            {
                await Execute(client, $"CREATE FUNCTION {prefix}F() RETURNS {type} AS BEGIN RETURN {expression} END");
                await Execute(client, $"CREATE PROCEDURE {prefix}P AS BEGIN DECLARE @v {type} = {expression}; RETURN @v END");
                foreach (var name in new[] { prefix+"F", prefix+"P" })
                {
                    await using var cmd = new SqlCommand(name, client) { CommandType = CommandType.StoredProcedure };
                    var ret = cmd.Parameters.Add("RETURN_VALUE", SqlDbType.Int);
                    ret.Direction = ParameterDirection.ReturnValue;
                    try
                    {
                        events.Add(await cmd.ExecuteNonQueryAsync());
                        events.Add(ret.Value ?? "unset");
                    }
                    catch (SqlException ex)
                    {
                        foreach (SqlError e in ex.Errors) { events.Add((e.Number,e.Class,e.State)); if (e.Number == 282) events.Add(e.Message); }
                    }
                }
            }
            finally
            {
                await Execute(client, $"DROP PROCEDURE IF EXISTS {prefix}P");
                await Execute(client, $"DROP FUNCTION IF EXISTS {prefix}F");
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }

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
                    $"SELECT COUNT(*) FROM {prefix}",
                    "SET NOCOUNT ON",
                    $"SELECT id FROM {prefix} WHERE id=2",
                    $"SELECT id FROM {prefix} WHERE id=2",
                    $"INSERT {prefix} OUTPUT inserted.id VALUES(4)",
                    $"SET NOCOUNT OFF; SELECT id FROM {prefix} WHERE id=2; SET NOCOUNT ON; SELECT id FROM {prefix} WHERE id=3; SET NOCOUNT OFF; UPDATE {prefix} SET id=id OUTPUT inserted.id"
                })
                {
                    await using var cmd = new SqlCommand(sql,client);
                    if (rpc) cmd.Parameters.Add("@unused",System.Data.SqlDbType.Int).Value = 1;
                    cmd.StatementCompleted += (_, done) => events.Add(("completed", done.RecordCount));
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
