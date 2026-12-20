using System.Data;
using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(2999)]
    [InlineData(5077)]
    [InlineData(8731)]
    public async Task ApplyTransport(int seed)
    {
        var rng = new Random(seed);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        if (reference != null)
        {
            await reference.OpenAsync();
            await VerifyReference(reference);
        }
        string[] prefixes = ["__POCKETTSQL_BLOB_HEX_V1__:", "b", "s", "h", "f", "😀\0"];
        for (int trial = 0; trial < 24; trial++)
        {
            var bytes = new byte[trial % 8 == 0 ? 16 : rng.Next(1,32)];
            rng.NextBytes(bytes);
            var text = prefixes[trial % prefixes.Length] + Convert.ToHexString(bytes);
            long integer = 9007199254740993L + 2 * rng.Next(100000);
            double real = BitConverter.Int64BitsToDouble(0x3ff0000000000000L + rng.Next(1000000));
            var inputs = new[] { ("@t","txt"), ("@b","payload"), ("@n","big"), ("@f","fp") };

            async Task<(string Schema, string Rows)> Read(SqlConnection conn, string sql)
            {
                await using var cmd = new SqlCommand(sql, conn);
                cmd.Parameters.Add("@t",SqlDbType.NVarChar,128).Value = text;
                cmd.Parameters.Add("@b",SqlDbType.VarBinary,32).Value = bytes;
                cmd.Parameters.Add("@n",SqlDbType.BigInt).Value = integer;
                cmd.Parameters.Add("@f",SqlDbType.Float).Value = real;
                await using var r = await cmd.ExecuteReaderAsync();
                var schema = r.GetColumnSchema().Select(c => new {
                    c.ColumnName, c.DataTypeName, c.ColumnSize, c.AllowDBNull, c.NumericScale, c.NumericPrecision
                }).ToArray();
                var rows = new List<object?[]>();
                while (await r.ReadAsync())
                    rows.Add(Enumerable.Range(0,r.FieldCount).Select(i => Cell(r,i)).ToArray());
                return (JsonSerializer.Serialize(schema),JsonSerializer.Serialize(rows));
            }

            async Task<string?> Compare((string Arg, string Name)[] projection, int shape)
            {
                var project = string.Join(",",projection.Select(p => p.Arg+" AS "+p.Name));
                string direct = "SELECT "+project;
                string right = shape switch {
                    0 => $"(SELECT {project}) x",
                    1 => $"(VALUES({string.Join(",",projection.Select(p => p.Arg))})) x({string.Join(",",projection.Select(p => p.Name))})",
                    _ => $"(SELECT {project} WHERE a.k=1) x"
                };
                string sql = "SELECT x.* FROM (VALUES(1)) a(k) " +
                    (shape == 2 ? "OUTER" : "CROSS") + " APPLY " + right;
                var actual = await Read(local, sql);
                var baseline = await Read(local, direct);
                var input = JsonSerializer.Serialize(new[] { projection.Select(p => p.Arg switch {
                    "@t" => (object)text, "@b" => Convert.ToHexString(bytes),
                    "@n" => integer, "@f" => BitConverter.DoubleToInt64Bits(real),
                    _ => throw new InvalidOperationException()
                }).ToArray() });
                if (input != baseline.Rows)
                    return $"{direct} direct {baseline.Rows} input {input}";
                if (actual.Rows != baseline.Rows)
                    return $"{sql} local {actual.Rows} direct {baseline.Rows}";
                if (reference != null)
                {
                    var expected = await Read(reference, sql);
                    if (expected != actual)
                        return $"{sql} reference {expected} local {actual}";
                }
                return null;
            }

            for (int shape=0; shape<3; shape++)
            {
                var fields = inputs;
                if (await Compare(fields, shape) is not string failure) continue;
                for (int i=0; i<fields.Length && fields.Length>1;)
                {
                    var subset = fields.Where((_,n) => n != i).ToArray();
                    if (await Compare(subset, shape) is string smaller)
                    {
                        fields = subset;
                        failure = smaller;
                        i = 0;
                    }
                    else i++;
                }
                Assert.Fail($"seed={seed} trial={trial} {failure}");
            }
        }
    }

    [Fact]
    public async Task ApplyTransportNestedDocuments()
    {
        const string body = @"SELECT CAST(12345678901234567890.123456789 AS DECIMAL(38,9)) AS [a.v],
            0x0001FF AS b, N'__POCKETTSQL_BLOB_HEX_V1__:4142' AS t FOR JSON PATH";
        static async Task<string[]> CaptureDocuments(string connection, bool verify)
        {
            await using var conn = new SqlConnection(connection);
            await conn.OpenAsync();
            if (verify) await VerifyReference(conn);
            var results = new List<string>();
            foreach (var sql in new[] {body, $"SELECT ({body}) AS j", $"SELECT ({body}) AS j FOR JSON PATH"})
            {
                await using var cmd = new SqlCommand(sql, conn);
                var json = Assert.IsType<string>(await cmd.ExecuteScalarAsync());
                using var doc = JsonDocument.Parse(json);
                var row = doc.RootElement[0];
                if (row.TryGetProperty("j", out var inner)) row = inner[0];
                Assert.Equal("12345678901234567890.123456789", row.GetProperty("a").GetProperty("v").GetRawText());
                Assert.Equal("AAH/", row.GetProperty("b").GetString());
                Assert.Equal("__POCKETTSQL_BLOB_HEX_V1__:4142", row.GetProperty("t").GetString());
                results.Add(json);
            }
            return results.ToArray();
        }

        var actual = await CaptureDocuments(fx.ConnectionString(encrypt:false, pooling:false), false);
        Assert.Equal(actual[0], actual[1]);
        if (ReferenceConnection() is string cs)
            Assert.Equal(await CaptureDocuments(cs, true), actual);
    }
}
