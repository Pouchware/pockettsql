using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task TemporalConversions()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        await using var oracle = new SqlConnection(cs);
        await using var candidate = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await oracle.OpenAsync();
        await VerifyReference(oracle);
        await candidate.OpenAsync();
        static async Task<object> Observe(SqlConnection client, string sql)
        {
            await using var command = new SqlCommand(sql, client);
            try { return await command.ExecuteScalarAsync() ?? "no result"; }
            catch (SqlException e) { return (e.Number, e.Class, e.State); }
        }
        var failures = new List<string>();
        foreach (var temporal in new[] { "date", "time", "datetime2", "datetimeoffset" })
        foreach (var numeric in new[] { "bit","tinyint","smallint","int","bigint","decimal(12,3)","money","smallmoney","float","real" })
        foreach (var (source, target) in new[] { (temporal, numeric), (numeric, temporal) })
        foreach (var sql in new[] {
            $"SELECT CAST(CAST(NULL AS {source}) AS {target})",
            $"SELECT TRY_CAST(CAST(NULL AS {source}) AS {target})",
            $"SELECT CONVERT({target},CAST(NULL AS {source}))",
            $"SELECT TRY_CONVERT({target},CAST(NULL AS {source}))" })
        {
            var expected = await Observe(oracle, sql);
            var actual = await Observe(candidate, sql);
            if (!Equals(expected,actual)) failures.Add($"{sql} expected {expected} got {actual}");
        }
        Assert.True(failures.Count == 0, string.Join(Environment.NewLine, failures));
    }
}
