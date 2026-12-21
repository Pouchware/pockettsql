using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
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
