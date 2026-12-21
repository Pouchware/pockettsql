using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task WriteDiagnosticsBigintLiteral()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Dest{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(t TINYINT, b BIGINT); INSERT {table} VALUES (7,8)");
            try
            {
                foreach (var sql in new[] { $"INSERT {table} VALUES (1, 'bad')", $"UPDATE {table} SET b='bad'" })
                {
                    var error = await Assert.ThrowsAsync<SqlException>(async () => { await Execute(client, sql); });
                    foreach (SqlError e in error.Errors) events.Add((e.Number,e.Class,e.State));
                    await using var cmd = new SqlCommand($"SELECT t,b FROM {table}", client);
                    await using var rows = await cmd.ExecuteReaderAsync();
                    Assert.True(await rows.ReadAsync());
                    events.Add((rows.GetByte(0),rows.GetInt64(1)));
                    Assert.False(await rows.ReadAsync());
                }
            }
            finally { await Execute(client, $"DROP TABLE {table}"); }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        var expected = await Run(cs, true);
        Assert.Equal(expected, await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }

    [Theory]
    [InlineData("date", "20240231")]
    [InlineData("int", "not an integer")]
    [InlineData("tinyint", "256")]
    [InlineData("tinyint", "-1")]
    [InlineData("smallint", "32768")]
    [InlineData("smallint", "-32769")]
    [InlineData("int", "2147483648")]
    [InlineData("bigint", "9223372036854775808")]
    [InlineData("decimal(6,2)", "invalid")]
    [InlineData("bigint", "invalid")]
    [InlineData("float", "invalid")]
    [InlineData("decimal(6,2)", "9999.995")]
    public async Task WriteDiagnostics(string type, string input)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Diagnostics{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(src nvarchar(30), dest {type} NULL)");
            try
            {
                await Execute(client, $"INSERT {table}(src) VALUES(N'{input}')");
                foreach (var sql in new[] {
                    $"INSERT {table}(dest) SELECT src FROM {table}",
                    $"UPDATE {table} SET dest=src",
                    $"ALTER TABLE {table} ALTER COLUMN src {type} NULL",
                })
                {
                    try { await Execute(client, sql); events.Add("ok"); }
                    catch (SqlException error)
                    {
                        foreach (SqlError e in error.Errors) events.Add((e.Number,e.Class,e.State));
                    }
                    events.Add("end");
                }
                await using var cmd = new SqlCommand($"SELECT src,dest FROM {table}", client);
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync()) events.Add((rows.GetValue(0),rows.GetValue(1)));
            }
            finally { await Execute(client, $"DROP TABLE {table}"); }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
