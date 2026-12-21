using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("tinyint","256")]
    [InlineData("int","(2147483647+1)")]
    [InlineData("int","(1/0)")]
    [InlineData("int","2147483648",true)]
    [InlineData("decimal(6,2)","9999.995",true)]
    [InlineData("date","'20240231'",true)]
    [InlineData("int","(2147483647+1)",true)]
    [InlineData("int","(1/0)",true)]
    [InlineData("tinyint","256",true)]
    [InlineData("tinyint","(-1)")]
    [InlineData("int","2147483648")]
    [InlineData("int","'invalid'")]
    [InlineData("int","(7/2)")]
    [InlineData("int","12.8")]
    [InlineData("bit","9")]
    [InlineData("smallint","'42'")]
    [InlineData("decimal(6,2)","12.345")]
    [InlineData("decimal(6,2)","(-12.345)")]
    [InlineData("decimal(6,2)","9999.995")]
    [InlineData("decimal(24,6)","9007199254740993.123456")]
    [InlineData("char(5)","'a'")]
    [InlineData("nvarchar(3)","N'abcd'")]
    [InlineData("varchar(3)","'abcd'")]
    [InlineData("binary(4)","0x1234")]
    [InlineData("date","'20240131'")]
    [InlineData("date","'20240231'")]
    public async Task DefaultCoercion(string type, string expression, bool supplied = false)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.DefCoerce{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            try
            {
                foreach (var sql in supplied ? new[] {
                    $"CREATE TABLE {table}(id int NULL, v {type} NULL)",
                    $"INSERT {table}(id,v) VALUES(1,{expression})",
                    $"INSERT {table}(id,v) SELECT 2,{expression}",
                    $"INSERT {table}(id) VALUES(3)",
                    $"UPDATE {table} SET v={expression}",
                } : new[] {
                    $"CREATE TABLE {table}(id int NULL, v {type} NULL DEFAULT {expression})",
                    $"INSERT {table} DEFAULT VALUES",
                    $"INSERT {table}(id) VALUES(1),(2)",
                    $"INSERT {table}(id,v) VALUES(3,DEFAULT)",
                    $"INSERT {table}(id) SELECT 4",
                })
                {
                    try { await Execute(client, sql); events.Add("ok"); }
                    catch (SqlException error)
                    {
                        foreach (SqlError e in error.Errors) events.Add((e.Number,e.Class,e.State));
                        if (sql.StartsWith("CREATE")) return events;
                    }
                }
                await using var cmd = new SqlCommand($"SELECT id,v FROM {table} ORDER BY id", client);
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync())
                {
                    events.Add(rows.GetValue(0));
                    events.Add(rows.GetValue(1));
                }
            }
            finally { await Execute(client, $"DROP TABLE IF EXISTS {table}"); }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
