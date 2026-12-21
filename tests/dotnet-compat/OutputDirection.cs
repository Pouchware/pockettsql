using System.Data;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("sp_prepare")]
    [InlineData("sp_prepexec")]
    [InlineData("function")]
    public async Task PreparedDirection(string kind)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.PreparedDirection{Guid.NewGuid():N}";
        var fn = table+"F";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(v int)");
            try
            {
                if (kind == "function")
                    await Execute(client, $"CREATE FUNCTION {fn}(@v int) RETURNS int AS BEGIN RETURN @v END");
                foreach (var output in new[] { true, false })
                {
                    var marker = output ? " OUTPUT" : "";
                    var sql = $"INSERT {table} VALUES(@v)";
                    var args = $"@h OUTPUT,N'@v int',N'{sql}'";
                    var call = kind switch
                    {
                        "function" => $"EXEC {fn} @r{marker}",
                        "sp_prepare" => $"EXEC sp_prepare {args}; EXEC sp_execute @h,@r{marker}",
                        _ => $"EXEC sp_prepexec {args},@r{marker}"
                    };
                    await using var cmd = new SqlCommand($"""
                        DECLARE @h int,@r int=7;
                        BEGIN TRY
                            {call};
                            SELECT 0,0,0,@r;
                        END TRY
                        BEGIN CATCH
                            SELECT ERROR_NUMBER(),ERROR_SEVERITY(),ERROR_STATE(),@r;
                        END CATCH
                        IF @h IS NOT NULL EXEC sp_unprepare @h;
                        """,client);
                    await using (var reader = await cmd.ExecuteReaderAsync())
                    {
                        Assert.True(await reader.ReadAsync());
                        for (var i=0;i<4;i++) events.Add(reader.GetValue(i));
                        Assert.False(await reader.NextResultAsync());
                    }
                    await using var inspect = new SqlCommand($"SELECT COUNT(*) FROM {table}",client);
                    events.Add((int)(await inspect.ExecuteScalarAsync())!);
                }
            }
            finally
            {
                if (kind == "function") await Execute(client,$"DROP FUNCTION IF EXISTS {fn}");
                await Execute(client,$"DROP TABLE {table}");
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }

    [Theory]
    [InlineData(false,false)]
    [InlineData(true,false)]
    [InlineData(false,true)]
    [InlineData(true,true)]
    public async Task OutputDirection(bool dynamicSql, bool rpc)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Direction{Guid.NewGuid():N}";
        var proc = table+"Proc";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(v int)");
            try
            {
                var body = $"INSERT {table} VALUES(@v); SET @v=42";
                foreach (var declared in new[] { false, true })
                {
                    var def = declared ? "@v int OUTPUT" : "@v int";
                    if (!dynamicSql) await Execute(client, $"CREATE OR ALTER PROCEDURE {proc} {def} AS BEGIN {body} END");
                    foreach (var requested in new[] { true, false })
                    {
                        var name = dynamicSql ? "sp_executesql" : proc;
                        var call = dynamicSql ? $"{name} N'{body}',N'{def}'," : name;
                        var marker = requested ? " OUTPUT" : "";
                        await using var cmd = new SqlCommand(rpc ? name :
                            $"DECLARE @r int=7; EXEC {call} @v=@r{marker}; SELECT @r",client);
                        if (rpc)
                        {
                            cmd.CommandType = CommandType.StoredProcedure;
                            if (dynamicSql)
                            {
                                cmd.Parameters.Add("@stmt",SqlDbType.NVarChar,4000).Value = body;
                                cmd.Parameters.Add("@params",SqlDbType.NVarChar,4000).Value = def;
                            }
                            var arg = cmd.Parameters.Add("@v",SqlDbType.Int);
                            arg.Direction = requested ? ParameterDirection.InputOutput : ParameterDirection.Input;
                            arg.Value = 7;
                        }
                        try
                        {
                            if (rpc)
                            {
                                events.Add(await cmd.ExecuteNonQueryAsync());
                                events.Add(cmd.Parameters["@v"].Value);
                            }
                            else events.Add(await cmd.ExecuteScalarAsync() ?? "unset");
                        }
                        catch (SqlException ex)
                        {
                            foreach (SqlError e in ex.Errors) events.Add((e.Number,e.Class,e.State,e.Message));
                        }
                        await using var inspect = new SqlCommand($"SELECT COUNT(*) FROM {table}",client);
                        events.Add((int)(await inspect.ExecuteScalarAsync())!);
                    }
                }
            }
            finally
            {
                if (!dynamicSql) await Execute(client,$"DROP PROCEDURE IF EXISTS {proc}");
                await Execute(client,$"DROP TABLE {table}");
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
