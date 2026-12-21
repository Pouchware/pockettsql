using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(1933)]
    [InlineData(4583)]
    [InlineData(7919)]
    public async Task ConditionalScaleCampaign(int seed)
    {
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();

        static async Task<string> Read(SqlConnection connection, string sql)
        {
            await using var cmd = new SqlCommand(sql, connection);
            await using var reader = await cmd.ExecuteReaderAsync();
            var columns = reader.GetColumnSchema().Select(c => new {
                c.ColumnName, c.DataTypeName, c.ColumnSize, c.AllowDBNull, c.NumericPrecision, c.NumericScale
            }).ToArray();
            var cells = new List<object?[]>();
            for (int i = 0; i < 3; i++)
            {
                Assert.True(await reader.ReadAsync(), sql);
                cells.Add(Enumerable.Range(0, reader.FieldCount).Select(i => Cell(reader, i)).ToArray());
            }
            Assert.False(await reader.ReadAsync(), sql);
            Assert.False(await reader.NextResultAsync(), sql);
            return JsonSerializer.Serialize(new { columns, cells });
        }

        var random = new Random(seed);
        for (int trial = 0; trial < 32; trial++)
        {
            var literal = FormattableString.Invariant($"{random.Next(-999,1000)}.{random.Next(100000):D5}{new[]{4,5,6}[trial%3]}");
            var layers = Enumerable.Range(0, random.Next(1,5))
                .Select(_ => (Op:random.Next(4), Scale:random.Next(6))).ToList();
            string Query(IEnumerable<(int Op, int Scale)> steps)
            {
                string expr = $"'{literal}'";
                foreach (var (op, scale) in steps)
                {
                    var empty = $"CAST(NULL AS decimal(12,{scale}))";
                    expr = op switch {
                        0 => $"ISNULL({empty},{expr})",
                        1 => $"COALESCE({empty},{expr})",
                        2 => $"IIF(flag=1,{expr},{empty})",
                        _ => $"(CASE WHEN flag=1 THEN {expr} ELSE {empty} END)"
                    };
                    expr = $"CONVERT(varchar(40),{expr})";
                }
                return $"SELECT flag, {expr} AS rendered, CAST({expr} AS decimal(14,6))*1000000 AS amplified FROM (VALUES (1),(0),(CAST(NULL AS int))) t(flag) ORDER BY flag";
            }

            async Task<bool> Differs(string sql)
            {
                var expected = await Read(reference, sql);
                try { return expected != await Read(local, sql); }
                catch (SqlException) { return true; }
            }
            var original = Query(layers);
            if (!await Differs(original)) continue;
            for (int i = 0; i < layers.Count && layers.Count > 1;)
            {
                var reduced = layers.Where((_, index) => index != i).ToList();
                if (await Differs(Query(reduced))) { layers = reduced; i = 0; }
                else i++;
            }
            var minimal = Query(layers);
            log.WriteLine($"seed={seed} trial={trial} original={original} reduced={minimal}");
            Assert.Equal(await Read(reference, minimal), await Read(local, minimal));
            Assert.Fail("Original mismatch was not repeatable");
        }
    }
}
