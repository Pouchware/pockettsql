using System.Data.Common;
using System.Data.SqlTypes;
using System.Globalization;
using System.Numerics;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task DecimalRpcBoundaries()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await Check(local);
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        await Check(reference);

        static async Task Check(SqlConnection connection)
        {
            foreach (byte precision in new byte[] { 9, 10, 19, 20, 28, 29, 38 })
            foreach (byte scale in new byte[] { 0, 4, precision })
            {
                await using var cmd = new SqlCommand("SELECT @v AS amount, 42 AS sentinel", connection);
                var param = cmd.Parameters.Add("@v", System.Data.SqlDbType.Decimal);
                param.Precision = precision;
                param.Scale = scale;
                var digits = new string('9', precision);
                var literal = scale == 0 ? digits : digits.Insert(precision - scale, ".");
                if (scale == precision) literal = "0" + literal;
                foreach (string sign in new[] { "", "-" })
                {
                    var expected = SqlDecimal.Parse(sign + literal);
                    param.Value = expected;
                    await using var reader = await cmd.ExecuteReaderAsync();
                    Assert.True(await reader.ReadAsync());
                    var column = reader.GetColumnSchema()[0];
                    Assert.Equal((int)precision, column.NumericPrecision);
                    Assert.Equal((int)scale, column.NumericScale);
                    var actual = reader.GetSqlDecimal(0);
                    Assert.Equal(expected.Data, actual.Data);
                    Assert.Equal(expected.Scale, actual.Scale);
                    Assert.Equal(expected.IsPositive, actual.IsPositive);
                    Assert.Equal(42, reader.GetInt32(1));
                }
            }
        }
    }

    [Fact]
    public async Task CrossScaleRpcComparisons()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        var actual = await Run(local);
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        Assert.Equal(await Run(reference), actual);

        static async Task<List<string>> Run(SqlConnection connection)
        {
            var events = new List<string>();
            await using var cmd = new SqlCommand("""
                SELECT CASE WHEN @a < @b THEN -1 WHEN @a > @b THEN 1 ELSE 0 END AS cmp,
                       CASE WHEN @a IN (@b) THEN 1 ELSE 0 END AS same_value,
                       CASE WHEN @b BETWEEN @a AND @a THEN 1 ELSE 0 END AS in_range
                """, connection);
            var a = cmd.Parameters.Add("@a", System.Data.SqlDbType.Decimal);
            var b = cmd.Parameters.Add("@b", System.Data.SqlDbType.Decimal);
            a.Precision = b.Precision = 38;
            foreach (var seed in new[] { 43, 2027, 8009 })
            {
                var rng = new Random(seed);
                string Digits() => string.Concat(Enumerable.Range(0,38).Select(i =>
                    (char)('0' + rng.Next(i == 0 ? 1 : 0,10))));
                for (byte scale = 0; scale <= 38; scale++)
                {
                    a.Scale = scale;
                    b.Scale = (byte)(38 - scale);
                    var first = Digits();
                    var second = Digits();
                    var unit = scale == 0 || scale == 38 ? "0" : "1";
                    var equalA = unit.PadRight(Math.Min(38,scale+1),'0').PadLeft(38,'0');
                    var equalB = unit.PadRight(Math.Min(38,b.Scale+1),'0').PadLeft(38,'0');
                    foreach (var (sign,x,y) in new[] {
                        ("",first,second), ("-",first,second), ("",equalA,equalB)
                    })
                    {
                        static SqlDecimal Value(string sign, string digits, int scale)
                        {
                            var value = scale == 0 ? digits : digits.Insert(38-scale,".");
                            return SqlDecimal.Parse(sign + (scale == 38 ? "0" : "") + value);
                        }
                        a.Value = Value(sign,x,a.Scale);
                        b.Value = Value(sign,y,b.Scale);
                        var left = BigInteger.Parse(sign + x, CultureInfo.InvariantCulture);
                        var right = BigInteger.Parse(sign + y, CultureInfo.InvariantCulture);
                        int expected = (left * BigInteger.Pow(10,b.Scale))
                            .CompareTo(right * BigInteger.Pow(10,a.Scale));
                        await using var reader = await cmd.ExecuteReaderAsync();
                        Assert.True(await reader.ReadAsync());
                        int cmp = reader.GetInt32(0), eq = reader.GetInt32(1), range = reader.GetInt32(2);
                        string trace = $"seed={seed} a={a.Value} b={b.Value} cmp={cmp} eq={eq} range={range}";
                        Assert.True(cmp == expected && eq == (expected == 0 ? 1 : 0) && range == eq, trace);
                        events.Add(trace);
                        Assert.False(await reader.ReadAsync());
                    }
                }
            }
            return events;
        }
    }

    private static string DecimalQuery(decimal[] values, int precision, int scale, int shape)
    {
        var tuples = values.Select((v, i) => $"({i},'{v.ToString(CultureInfo.InvariantCulture)}')");
        string key = $"CAST(raw_value AS DECIMAL({precision},{scale}))";
        string order = shape switch { 0 => "amount", 1 => "2", _ => key };
        return $"""
            SELECT seq, {key} AS amount, MIN({key}) OVER () AS smallest,
                   MAX({key}) OVER () AS largest,
                   ROW_NUMBER() OVER (ORDER BY {key}, seq) AS position_in_order
            FROM (VALUES {string.Join(",", tuples)}) input_rows(seq,raw_value)
            ORDER BY {order},seq
            """;
    }

    private static async Task<(string Metadata, string Cells, bool MatchesModel)> DecimalResult(
        SqlConnection connection, string sql, decimal[] values)
    {
        await using var cmd = new SqlCommand(sql, connection);
        await using var reader = await cmd.ExecuteReaderAsync();
        string metadata = JsonSerializer.Serialize(reader.GetColumnSchema().Select(c => new {
            c.ColumnName, c.DataTypeName, c.ColumnSize, c.NumericPrecision, c.NumericScale, c.AllowDBNull
        }));
        var sorted = Enumerable.Range(0, values.Length).OrderBy(i => values[i]).ToArray();
        var rows = new List<object?[]>();
        bool matches = true;
        while (await reader.ReadAsync())
        {
            int pos = rows.Count;
            rows.Add(Enumerable.Range(0,reader.FieldCount).Select(i => Cell(reader,i)).ToArray());
            matches &= pos < sorted.Length && reader.GetInt32(0) == sorted[pos]
                && reader.GetSqlDecimal(1).Value == values[sorted[pos]]
                && reader.GetSqlDecimal(2).Value == values[sorted[0]]
                && reader.GetSqlDecimal(3).Value == values[sorted[^1]]
                && reader.GetInt64(4) == pos + 1;
        }
        return (metadata, JsonSerializer.Serialize(rows), matches && rows.Count == sorted.Length);
    }

    [Theory]
    [InlineData(6781)]
    [InlineData(9067)]
    [InlineData(12347)]
    public async Task ComputedDecimalOrder(int seed)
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
        for (int trial = 0; trial < 12; trial++)
        {
            int precision = new[] { 12, 19, 38 }[trial % 3];
            int scale = trial / 3 * 2;
            var values = Enumerable.Range(0, 8).Select(_ =>
                decimal.Round(random.Next(-999999, 999999) / 1000m, scale)).ToArray();
            values[0] = values[1];
            values[2] = 0;
            for (int shape = 0; shape < 3; shape++)
            {
                string Query(decimal[] v) => DecimalQuery(v, precision, scale, shape);
                async Task<string?> Difference(decimal[] v)
                {
                    var result = await DecimalResult(local, Query(v), v);
                    if (reference != null)
                    {
                        var oracle = await DecimalResult(reference, Query(v), v);
                        if (result.Cells != oracle.Cells) return "typed cells";
                        if (result.Metadata != oracle.Metadata) return "metadata";
                    }
                    return result.MatchesModel ? null : "local ordering model";
                }
                string? failure = await Difference(values);
                if (failure == null) continue;
                for (int i = 0; values.Length > 1 && i < values.Length;)
                {
                    var smaller = values.Where((_, j) => i != j).ToArray();
                    if (await Difference(smaller) == failure) { values = smaller; i = 0; }
                    else i++;
                }
                Assert.Fail($"seed={seed} trial={trial} shape={shape} {failure}\n{Query(values)}");
            }
        }
    }
}
