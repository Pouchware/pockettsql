using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("int","not_an_int")]
    [InlineData("int","2147483648")]
    [InlineData("tinyint","256")]
    [InlineData("smallint","32768")]
    [InlineData("bigint","invalid")]
    [InlineData("bigint","9223372036854775808")]
    public async Task TextIntegerMessages(string type,string input)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            foreach (var prefix in new[] { "", "N" })
            {
                await using var cmd = new SqlCommand(
                    $"BEGIN TRY SELECT CAST({prefix}'{input}' AS {type}); END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_STATE(),ERROR_MESSAGE(); END CATCH;", client);
                await using var row = await cmd.ExecuteReaderAsync();
                while (row.FieldCount != 3) { Assert.False(await row.ReadAsync()); Assert.True(await row.NextResultAsync()); }
                Assert.True(await row.ReadAsync());
                events.Add((row.GetInt32(0),row.GetInt32(1),row.GetString(2)));
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }

    [Theory]
    [InlineData("tinyint")]
    [InlineData("smallint")]
    [InlineData("int")]
    [InlineData("bigint")]
    public async Task TextIntegers(string type)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        await using var oracle = new SqlConnection(cs);
        await oracle.OpenAsync();
        await VerifyReference(oracle);
        await using var client = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await client.OpenAsync();
        static async Task<object> Probe(SqlConnection conn,string sql)
        {
            await using var cmd = new SqlCommand(sql, conn);
            try { return await cmd.ExecuteScalarAsync() ?? "no result"; }
            catch (SqlException e) { return (e.Number,e.Class,e.State); }
        }
        var differences = new List<string>();
        foreach (var prefix in new[] { "", "N" })
        foreach (var text in new[] { "0", "", " ", "256x", "32768x", "2147483648x", "-1x", "1 2", "+ 1", "1\t", "\t1", "\t", "1\n", "\n1", "1\r", "\r1", "1\v", "\v1", "1\f", "\f1", "+\t1", " - 1 ", "1 ", " 1", " 1", " ", "+", "-", " +1 ", "1.0", "1e3", "abc", "255", "256", "-1",
            "32767", "32768", "-32769", "2147483647", "2147483648", "-2147483649", "9223372036854775807",
            "9223372036854775808", "-9223372036854775809", "9999999999999999999999999999999999999999", "9999999999999999999999999999999x" })
        {
            var sql = $"SELECT CAST({prefix}'{text}' AS {type})";
            var expected = await Probe(oracle, sql);
            var actual = await Probe(client, sql);
            if (!Equals(expected,actual)) differences.Add($"{sql} expected {expected} got {actual}");
        }
        Assert.True(differences.Count == 0, string.Join(Environment.NewLine,differences));
    }
}
