using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task CachedPredicateConversions()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.KeysForRead{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(id INT PRIMARY KEY); INSERT {table} VALUES (0),(1),(2)");
            try
            {
                foreach (var value in new object[] { 1, "bad", 256, 1.9m, 2, (short)-1, (long)256, 256f, "ansi" })
                {
                    await using var cmd = new SqlCommand("sp_executesql",client) { CommandType=System.Data.CommandType.StoredProcedure };
                    cmd.Parameters.AddWithValue("@stmt",$"SELECT id FROM {table} WHERE id=@p");
                    cmd.Parameters.AddWithValue("@params","@p TINYINT");
                    if (value is "ansi") cmd.Parameters.Add("@p",System.Data.SqlDbType.VarChar,10).Value = value;
                    else cmd.Parameters.AddWithValue("@p",value);
                    try { events.Add(await cmd.ExecuteScalarAsync() ?? "unset"); }
                    catch (SqlException ex)
                    {
                        foreach (SqlError e in ex.Errors) events.Add((e.Number,e.Class,e.State,e.Message));
                    }
                }
            }
            finally { await Execute(client,$"DROP TABLE {table}"); }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task UnusedParameterConversion(bool alias)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Unused{Guid.NewGuid():N}";
        var type = table+"Code";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(a int)");
            try
            {
                if (alias) await Execute(client,$"CREATE TYPE {type} FROM tinyint");
                foreach (var v in new[] {256,5,256})
                {
                    await using var cmd = new SqlCommand("sp_executesql",client) { CommandType=System.Data.CommandType.StoredProcedure };
                    cmd.Parameters.AddWithValue("@stmt",$"INSERT {table} VALUES (@a)");
                    cmd.Parameters.AddWithValue("@params",alias ? $"@a {type}" : "@a INT,@unused TINYINT");
                    if (!alias) cmd.Parameters.AddWithValue("@unused",v);
                    cmd.Parameters.AddWithValue("@a",alias ? v : 1);
                    try { events.Add(await cmd.ExecuteNonQueryAsync()); }
                    catch (SqlException ex)
                    {
                        foreach (SqlError e in ex.Errors) events.Add((e.Number,e.Class,e.State,e.Message));
                    }
                }
                await using var check = new SqlCommand($"SELECT a FROM {table} ORDER BY a",client);
                await using var rows = await check.ExecuteReaderAsync();
                while (await rows.ReadAsync()) events.Add(rows.GetInt32(0));
            }
            finally
            {
                await Execute(client,$"DROP TABLE {table}");
                if (alias) await Execute(client,$"DROP TYPE IF EXISTS {type}");
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task RpcParameterFailures(bool dynamicSql)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.RpcInvalid{Guid.NewGuid():N}";
        var proc = table+"P";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(v int)");
            try
            {
                var body = $"INSERT {table} VALUES(@input)";
                const string def = "@input tinyint";
                if (!dynamicSql) await Execute(client, $"CREATE PROCEDURE {proc} {def} AS {body}");
                await using var second = new SqlConnection(connectionString);
                await second.OpenAsync();
                foreach (var (session, value) in new (SqlConnection,object)[] {
                    (client,256), (client,256), (client,"bad"), (client,-1),
                    (client,1), (second,256), (client,"bad"), (client,-1), (client,2), (client,256) })
                {
                    await using var cmd = new SqlCommand(dynamicSql ? "sp_executesql" : proc,session)
                        { CommandType=System.Data.CommandType.StoredProcedure };
                    if (dynamicSql)
                    {
                        cmd.Parameters.AddWithValue("@stmt",body);
                        cmd.Parameters.AddWithValue("@params",def);
                    }
                    cmd.Parameters.AddWithValue("@input",value);
                    try { events.Add(await cmd.ExecuteNonQueryAsync()); }
                    catch (SqlException ex)
                    {
                        foreach (SqlError e in ex.Errors) events.Add((e.Number,e.Class,e.State,e.Message));
                    }
                }
                foreach (var stmt in new[] { "SET ANSI_WARNINGS OFF", "SET ANSI_WARNINGS ON" })
                {
                    await Execute(second,stmt);
                    await using var invalid = new SqlCommand(dynamicSql ? "sp_executesql" : proc,second)
                        { CommandType=System.Data.CommandType.StoredProcedure };
                    if (dynamicSql)
                    {
                        invalid.Parameters.AddWithValue("@stmt",body);
                        invalid.Parameters.AddWithValue("@params",def);
                    }
                    invalid.Parameters.AddWithValue("@input",256);
                    try { events.Add(await invalid.ExecuteNonQueryAsync()); }
                    catch (SqlException ex) { events.Add((ex.Number,ex.Class,ex.State)); }
                }
                await using var check = new SqlCommand($"SELECT v FROM {table} ORDER BY v",client);
                await using var rows = await check.ExecuteReaderAsync();
                while (await rows.ReadAsync()) events.Add(rows.GetInt32(0));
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

    [Theory]
    [InlineData("int","256","tinyint")]
    [InlineData("int","-1","tinyint")]
    [InlineData("bigint","2147483648","int")]
    [InlineData("varchar(8)","'bad'","int")]
    [InlineData("nvarchar(8)","N'bad'","bigint")]
    [InlineData("decimal(8,2)","999.99","decimal(4,2)")]
    [InlineData("varchar(12)","'2024-02-31'","date")]
    public async Task ParameterFailures(string source, string literal, string target)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Args{Guid.NewGuid():N}";
        var proc = table+"P";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(v int)");
            try
            {
                var body = $"INSERT {table} VALUES(1)";
                var def = $"@input {target}, @flag int";
                await Execute(client, $"CREATE PROCEDURE {proc} {def} AS {body}");
                foreach (var call in new[] { proc, $"sp_executesql N'{body}', N'{def}'," })
                foreach (var args in new[] { "@input=@v OUTPUT,@flag=@f", "@input=@v,@flag=@f", "@input=@v,@flag=@f OUTPUT", "@flag=@f OUTPUT,@input=@v" })
                {
                    await using var cmd = new SqlCommand($"""
                        DECLARE @v {source}={literal}, @f int=1;
                        BEGIN TRY
                            EXEC {call} {args};
                            SELECT 0,0,0,N'ok';
                        END TRY
                        BEGIN CATCH
                            SELECT ERROR_NUMBER(),ERROR_SEVERITY(),ERROR_STATE(),ERROR_MESSAGE();
                        END CATCH
                        """,client);
                    await using var reader = await cmd.ExecuteReaderAsync();
                    Assert.True(await reader.ReadAsync());
                    events.Add((reader.GetInt32(0),reader.GetInt32(1),reader.GetInt32(2),reader.GetString(3)));
                    Assert.False(await reader.ReadAsync());
                    Assert.False(await reader.NextResultAsync());
                }
                await using var check = new SqlCommand($"SELECT COUNT(*) FROM {table}",client);
                events.Add((int)(await check.ExecuteScalarAsync())!);
            }
            finally
            {
                await Execute(client,$"DROP PROCEDURE IF EXISTS {proc}");
                await Execute(client,$"DROP TABLE {table}");
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
