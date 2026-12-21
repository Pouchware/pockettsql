using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(1,256)]
    [InlineData(256,1)]
    [InlineData(1,2)]
    [InlineData(1,2,256)]
    public async Task ExecOutputOrder(int a,int b,int status = 3)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var proc = $"dbo.Ordered{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE PROCEDURE {proc} @a int OUTPUT,@b int OUTPUT AS BEGIN SET @a={a}; SET @b={b}; RETURN {status} END");
            try
            {
                foreach (var args in new[] { "@x OUTPUT,@y OUTPUT", "@b=@y OUTPUT,@a=@x OUTPUT", "@x,@y OUTPUT", "@x OUTPUT,@y" })
                {
                    await using var cmd = new SqlCommand($"""
                        DECLARE @x tinyint=7,@y tinyint=8,@r tinyint=9;
                        BEGIN TRY
                            EXEC @r={proc} {args};
                            SELECT @@ERROR,@x,@y,@r;
                        END TRY
                        BEGIN CATCH
                            SELECT ERROR_NUMBER(),@x,@y,@r;
                        END CATCH
                        """,client);
                    await using var reader = await cmd.ExecuteReaderAsync();
                    Assert.True(await reader.ReadAsync());
                    for (var i=0; i<4; i++) events.Add(reader.GetValue(i));
                }
            }
            finally { await Execute(client, $"DROP PROCEDURE {proc}"); }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }

    [Theory]
    [InlineData("bigint","2147483648","int")]
    [InlineData("int","256","tinyint")]
    [InlineData("int","-1","tinyint")]
    [InlineData("varchar(5)","'bad'","int")]
    [InlineData("bigint","2147483648","bigint")]
    [InlineData("decimal(6,2)","1.75","int")]
    [InlineData("varchar(8)","'abcdef'","varchar(3)")]
    public async Task ExecAssignments(string source, string literal, string target)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var prefix = $"dbo.Assign{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            client.InfoMessage += (_, args) => { foreach (SqlError e in args.Errors) events.Add((e.Number,e.Class,e.State,e.Message)); };
            try
            {
                await Execute(client, $"CREATE FUNCTION {prefix}F() RETURNS {source} AS BEGIN RETURN {literal} END");
                await Execute(client, $"CREATE PROCEDURE {prefix}P @v {source} OUTPUT AS SET @v={literal}");
                foreach (var call in new[] { $"EXEC @r={prefix}F", $"EXEC {prefix}P @v=@r OUTPUT" })
                {
                    var before = events.Count;
                    await using var cmd = new SqlCommand($"""
                        DECLARE @r {target} = '7';
                        BEGIN TRY
                            {call};
                            SELECT @@ERROR,0,0,@r;
                        END TRY
                        BEGIN CATCH
                            SELECT ERROR_NUMBER(),ERROR_SEVERITY(),ERROR_STATE(),@r,ERROR_MESSAGE();
                        END CATCH
                        """,client);
                    try
                    {
                        await using var reader = await cmd.ExecuteReaderAsync();
                        do
                        {
                            while (await reader.ReadAsync())
                                for (var i=0; i<reader.FieldCount; i++) events.Add(reader.GetValue(i));
                        } while (await reader.NextResultAsync());
                    }
                    catch (SqlException ex) { events.Add((ex.Number,ex.Class,ex.State)); }
                    Assert.True(events.Count > before);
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
}
