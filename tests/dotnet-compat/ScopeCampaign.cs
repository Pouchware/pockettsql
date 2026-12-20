using System.Data.Common;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    // Nested aliases intentionally shadow one another. Every level consumes
    // exactly one INT column, so deleting any level is a valid reduction.
    private record Layer(int Op, int K, string Gap, string Name);
    private static (string Sql, int Expected) ScopeQuery(int input, Layer[] layers)
    {
        var sql = $"SELECT CAST({input} AS INT) AS [value]";
        var name = "[value]";
        int value = input;
        foreach (var layer in layers)
        {
            var x = $"[q].{name}";
            var k = layer.K;
            var (expr, next) = layer.Op switch {
                0 => ($"({x} + {k})", value + k),
                1 => ($"({x} - {k})", value - k),
                2 => ($"CASE WHEN {x} < 0 THEN -{x} ELSE {x} END", Math.Abs(value)),
                3 => ($"ISNULL(NULLIF({x}, 0), {k})", value == 0 ? k : value),
                _ => ($"({x} % {k})", value % k)
            };
            sql = $"SELECT{layer.Gap}{expr} AS {layer.Name} FROM ({sql}) AS [q]";
            value = next;
            name = layer.Name;
        }
        return ($"SELECT [q].{name} AS [result] FROM ({sql}) AS [q]", value);
    }

    private record Observation(int? Value, bool? Nullable = null, int? Precision = null,
        int? Scale = null, int? Size = null, string? Failure = null);

    [Theory]
    [InlineData(5011)]
    [InlineData(8491)]
    [InlineData(14753)]
    public async Task NestedScopeCampaign(int seed)
    {
        var random = new Random(seed);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        if (reference != null)
        {
            await reference.OpenAsync();
            await VerifyReference(reference);
        }
        static async Task<Observation> Read(SqlConnection conn, string sql)
        {
            try
            {
                await using var cmd = new SqlCommand(sql, conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                var col = reader.GetColumnSchema().Single();
                if (col.ColumnName != "result" || col.DataTypeName != "int") return new(null, Failure: $"unexpected {col.ColumnName}/{col.DataTypeName}");
                if (!await reader.ReadAsync()) return new(null, Failure: "missing row");
                int? cell = reader.IsDBNull(0) ? null : reader.GetInt32(0);
                if (await reader.ReadAsync()) return new(null, Failure: "extra row");
                return new(cell, col.AllowDBNull, col.NumericPrecision, col.NumericScale, col.ColumnSize);
            }
            catch (SqlException e) { return new(null, Failure: $"error {e.Number}/{e.Class}/{e.State}"); }
        }
        string[] names = ["[order]", "[value]", "[a b]", "[a]]b]", "[a.b]"];
        string[] gaps = [" ", "/* projection */ ", " -- projection\r\n", " /* outer /* inner */ end */ "];
        for (int trial = 0; trial < 32; trial++)
        {
            var input = random.Next(-15,16);
            var layers = Enumerable.Range(0,random.Next(2,9)).Select(_ => new Layer(
                random.Next(5), random.Next(1,11), gaps[random.Next(gaps.Length)], names[random.Next(names.Length)])).ToArray();
            async Task<string?> Difference(Layer[] path)
            {
                var (sql, expected) = ScopeQuery(input, path);
                var actual = await Read(local, sql);
                if (reference != null && await Read(reference, sql) != actual) return "typed comparison";
                return actual.Failure ?? (actual.Value == expected ? null : "integer model");
            }
            var failure = await Difference(layers);
            if (failure == null) continue;
            for (int i = 0; i < layers.Length;)
            {
                var smaller = layers.Where((_, j) => i != j).ToArray();
                if (await Difference(smaller) == failure) { layers = smaller; i = 0; }
                else i++;
            }
            var example = ScopeQuery(input, layers);
            Assert.Fail($"seed={seed} trial={trial} {failure} expected={example.Expected} actual={await Read(local, example.Sql)}\n{example.Sql}");
        }
    }
}
