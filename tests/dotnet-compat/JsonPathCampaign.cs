using System.Data;
using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(2063)]
    [InlineData(6841)]
    [InlineData(11719)]
    public async Task JsonPathCampaign(int seed)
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

        async Task<(string Metadata, string[] Rows)> Read(SqlConnection conn, string sql, string doc)
        {
            await using var cmd = new SqlCommand(sql, conn);
            cmd.Parameters.Add("@doc", SqlDbType.NVarChar, -1).Value = doc;
            await using var reader = await cmd.ExecuteReaderAsync();
            var schema = reader.GetColumnSchema().Select(c => new {
                c.ColumnName, c.DataTypeName, c.ColumnSize, c.AllowDBNull, c.NumericPrecision, c.NumericScale
            });
            var rows = new List<string>();
            while (await reader.ReadAsync())
                rows.Add(JsonSerializer.Serialize(Enumerable.Range(0,reader.FieldCount).Select(i => Cell(reader,i))));
            return (JsonSerializer.Serialize(schema), rows.ToArray());
        }

        const string typed = "SELECT value,amount FROM OPENJSON(@doc) WITH (value NVARCHAR(MAX) '$.v', amount DECIMAL(38,9) '$.v')";
        const string members = "SELECT [key],value,[type] FROM OPENJSON(@doc) ORDER BY [key],LEN(value)";
        for (int trial=0; trial<24; trial++)
        {
            string number = (trial % 2 == 0 ? "-" : "") +
                string.Concat(Enumerable.Range(0,29).Select(_ => (char)('1'+random.Next(9)))) +
                "." + random.Next(1000000000).ToString("D9",System.Globalization.CultureInfo.InvariantCulture);
            int depth = random.Next(1,6);
            async Task<string?> Difference(int levels)
            {
                var path = "$" + string.Concat(Enumerable.Repeat(".\"a.b\"[0]",levels));
                var doc = "{\"v\":"+number+",\"v\":2,\"other\":0}";
                for (int i=0;i<levels;i++) doc = "{\"a.b\":["+doc+"]}";
                var pick = $"JSON_QUERY(@doc, '{path}')";
                var scalar = $"SELECT JSON_VALUE(JSON_MODIFY(@doc, '{path}.other', 42), '{path}.v') AS token";
                var values = new[] { scalar, typed.Replace("@doc",pick), members.Replace("@doc",pick) };
                for (int i=0; i<values.Length; i++)
                {
                    var sql = values[i];
                    var actual = await Read(local,sql,doc);
                    if (reference != null)
                    {
                        var expected = await Read(reference,sql,doc);
                        if (expected.Metadata != actual.Metadata || !expected.Rows.SequenceEqual(actual.Rows))
                            return $"{sql} reference={JsonSerializer.Serialize(expected.Rows)} {expected.Metadata} local={JsonSerializer.Serialize(actual.Rows)} {actual.Metadata}";
                    }
                    var exact = System.Data.SqlTypes.SqlDecimal.Parse(number);
                    var expectedRows = i switch {
                        0 => new[] { JsonSerializer.Serialize(new[] { number }) },
                        1 => new[] { JsonSerializer.Serialize(new object[] { number, new { exact.IsPositive, exact.Scale, exact.Data } }) },
                        _ => new[] {
                            JsonSerializer.Serialize(new object[] { "other", "0", 2 }),
                            JsonSerializer.Serialize(new object[] { "v", "2", 2 }),
                            JsonSerializer.Serialize(new object[] { "v", number, 2 })
                        }
                    };
                    if (!expectedRows.SequenceEqual(actual.Rows))
                        return $"{sql} expected={JsonSerializer.Serialize(expectedRows)} got={JsonSerializer.Serialize(actual.Rows)}";
                }
                return null;
            }
            if (await Difference(depth) is string failure)
            {
                for (int d=0; d<depth; d++)
                    if (await Difference(d) is string reduced) { depth=d; failure=reduced; break; }
                Assert.Fail($"seed={seed} trial={trial} levels={depth} value={number} {failure}");
            }
        }
    }

    [Fact]
    public async Task DocumentDiagnostics()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        if (reference != null)
        {
            await reference.OpenAsync();
            await VerifyReference(reference);
        }
        foreach (var (sql, number) in new[] {
            ("SELECT 1 AS n FOR JSON AUTO", 13600),
            ("SELECT 1 AS a,2 AS [a.b] WHERE 1=0 FOR JSON PATH", 13601),
            ("SELECT 1 AS [a..b] FOR JSON PATH", 13603),
            ("SELECT 1+1 FOR JSON PATH", 13605),
            ("SELECT JSON_VALUE(N'{}', N'$.missing[0')", 13607),
            ("SELECT JSON_VALUE(N'{}', N'bad')", 13607),
            ("SELECT JSON_VALUE(N'{}', N'$..a')", 13607),
            ("SELECT JSON_VALUE(N'{}', N'$[x]')", 13607),
            ("SELECT JSON_VALUE(N'{}', N'$[0x]')", 13607),
            ("SELECT JSON_VALUE(N'{}', N'$[1]x')", 13607),
            ("SELECT JSON_VALUE(N'{}', N'$.\"x')", 13607),
            ("SELECT JSON_VALUE(N'{}', N'strict $.missing')", 13608),
            ("SELECT JSON_VALUE(N'{', N'$.missing')", 13609),
            ("SELECT JSON_VALUE(N'{}', N'strict $')", 13623),
            ("SELECT JSON_QUERY(N'[1]', N'strict $[0]')", 13624),
            ("SELECT JSON_VALUE(N'[\"" + new string('x',4001) + "\"]', N'strict $[0]')", 13625)
        })
        {
            var actual = await Assert.ThrowsAsync<SqlException>(() => Execute(local,sql));
            Assert.Equal((number, (byte)16), (actual.Number,actual.Class));
            if (reference == null) continue;
            var expected = await Assert.ThrowsAsync<SqlException>(() => Execute(reference,sql));
            Assert.Equal((expected.Number,expected.Class,expected.State), (actual.Number,actual.Class,actual.State));
        }
    }
}
