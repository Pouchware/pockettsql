using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task<string> ScalarSnapshot(SqlConnection conn, string sql)
    {
        try { return await ReadScalarSnapshot(conn, sql); }
        catch (SqlException error) { return $"error {error.Number} {error.Class} {error.State}"; }
    }

    private static async Task<string> ReadScalarSnapshot(SqlConnection conn, string sql)
    {
        await using var cmd = new SqlCommand(sql, conn);
        await using var reader = await cmd.ExecuteReaderAsync();
        var c = Assert.Single(reader.GetColumnSchema());
        Assert.True(await reader.ReadAsync(), sql);
        var snapshot = JsonSerializer.Serialize(new {
            c.ColumnName, c.DataTypeName, c.NumericPrecision, c.NumericScale, c.AllowDBNull,
            Value = Cell(reader, 0)
        });
        Assert.False(await reader.ReadAsync(), sql);
        Assert.False(await reader.NextResultAsync(), sql);
        return snapshot;
    }

    [Fact]
    public async Task ArithmeticCampaign()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        if (reference != null)
        {
            await reference.OpenAsync();
            if (Environment.GetEnvironmentVariable("POCKET_ARITHMETIC_EDGE") == "1")
            {
                Assert.NotEqual("1", Environment.GetEnvironmentVariable("MSSQL_ORACLE_REQUIRED"));
                await using var edition = new SqlCommand("SELECT @@VERSION", reference);
                Assert.Contains("Azure SQL Edge", (string)(await edition.ExecuteScalarAsync())!);
                log.WriteLine("Exploratory SQL Edge comparison only.");
            }
            else await VerifyReference(reference);
        }

        var domains = new[] { (38,2), (38,38), (12,6), (35,0), (22,16), (38,0) };
        var failures = new List<string>();
        foreach (var (p,s) in domains)
        foreach (var (q,t) in domains)
        foreach (var op in "+-*/%")
        foreach (var missing in new[] { true, false })
        {
            var x = missing ? "NULL" : s == 0 ? "1" : "0.5";
            var y = missing ? "NULL" : t == 0 ? "1" : "0.5";
            var expr = $"CAST({x} AS decimal({p},{s})) {op} CAST({y} AS decimal({q},{t}))";
            var direct = $"SELECT {expr} AS v";
            var baseline = await ScalarSnapshot(local, direct);
            // SQL Edge also overflows when aligning 1 to scale 38 for remainder.
            var overflow = !missing && ((s == 38 && t == 38 && op == '+') ||
                (op == '%' && Math.Abs(s - t) == 38));
            if (overflow ? baseline != "error 8115 16 2" : baseline.StartsWith("error "))
                failures.Add($"{direct} unexpected outcome {baseline}");
            foreach (var sql in new[] {
                direct,
                $"SELECT v FROM ({direct}) AS d",
                $"WITH d AS ({direct}) SELECT v FROM d"
            })
            {
                var actual = sql == direct ? baseline : await ScalarSnapshot(local, sql);
                var expected = reference == null ? baseline : await ScalarSnapshot(reference, sql);
                if (actual != expected || actual != baseline)
                    failures.Add($"{sql}\nexpected {expected}\ndirect {baseline}\nactual {actual}");
            }
        }
        Assert.True(failures.Count == 0, $"{failures.Count} mismatches\n" + string.Join("\n", failures.Take(5)));
    }
}
