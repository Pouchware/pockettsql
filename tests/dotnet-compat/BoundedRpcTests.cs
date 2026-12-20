using System.Data.Common;
using System.Data;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    // Exercise reuse of one prepared statement across byte and UTF-16
    // boundaries. Never hand SqlClient an input that it must truncate.
    private static IEnumerable<(string? Unicode, string? Ansi, byte[]? Bytes)> BoundaryRows()
    {
        foreach (int seed in new[] { 9781, 20531, 99173 })
        {
            var random = new Random(seed);
            foreach (int width in new[] { 100, 1, 99, 0, 2, 98, 50, 100 })
            {
                var text = new System.Text.StringBuilder();
                while (text.Length < width)
                {
                    var token = random.Next(6) switch {
                        0 => "😀", 1 => "ç", 2 => "漢", 3 => "e\u0301", 4 => " ", _ => "a"
                    };
                    text.Append(token.Length <= width - text.Length ? token : "x");
                }
                byte[] bytes = new byte[width];
                random.NextBytes(bytes);
                string ansi = new(Enumerable.Range(0, width).Select(_ => (char)random.Next(32,127)).ToArray());
                yield return (text.ToString(), ansi, bytes);
                yield return (null, ansi, null);
                yield return (text.ToString(), null, bytes);
            }
        }
    }

    private static async Task<List<string>> BoundedParameters(SqlConnection conn, bool prepare)
    {
        await Execute(conn, "CREATE TABLE #BoundedRpc(id INT PRIMARY KEY, n NVARCHAR(100), v VARCHAR(100), b VARBINARY(100))");
        await using var insert = new SqlCommand("INSERT INTO #BoundedRpc(id,n,v,b) VALUES(@id,@n,@v,@b)",conn);
        var id = insert.Parameters.Add("@id", SqlDbType.Int);
        var n = insert.Parameters.Add("@n", SqlDbType.NVarChar,100);
        var v = insert.Parameters.Add("@v", SqlDbType.VarChar,100);
        var b = insert.Parameters.Add("@b", SqlDbType.VarBinary,100);
        if (prepare) await insert.PrepareAsync();
        var rows = new (string? Unicode, string? Ansi, byte[]? Bytes)[] {
            (string.Concat(Enumerable.Repeat("😀",50)),new string('x',100),Enumerable.Range(0,100).Select(i => (byte)i).ToArray()),
            ("","",Array.Empty<byte>()),
            (null,null,null),
            ("İğüşöç  ","tail  ",new byte[] {255,0,127,0}),
            ("a\0b","a\0b",new byte[] {0}),
            ("€","café € Ã©",new byte[] {0x80,0xe9})
        }.Concat(BoundaryRows()).ToArray();
        for (int i=0; i<rows.Length; i++)
        {
            id.Value = i;
            n.Value = (object?)rows[i].Unicode ?? DBNull.Value;
            v.Value = (object?)rows[i].Ansi ?? DBNull.Value;
            b.Value = (object?)rows[i].Bytes ?? DBNull.Value;
            Assert.Equal(1, await insert.ExecuteNonQueryAsync());
        }

        await using var command = new SqlCommand("SELECT id,n,v,b FROM #BoundedRpc ORDER BY id",conn);
        await using var reader = await command.ExecuteReaderAsync();
        Assert.Equal("nvarchar", reader.GetDataTypeName(1));
        Assert.Equal("varchar", reader.GetDataTypeName(2));
        Assert.Equal(100, reader.GetColumnSchema()[2].ColumnSize);
        Assert.Equal("varbinary", reader.GetDataTypeName(3));
        var result = new List<string>();
        for (int i=0; i<rows.Length; i++)
        {
            Assert.True(await reader.ReadAsync());
            Assert.Equal(i, reader.GetInt32(0));
            Assert.Equal(rows[i].Unicode, reader.IsDBNull(1) ? null : reader.GetString(1));
            Assert.Equal(rows[i].Ansi, reader.IsDBNull(2) ? null : reader.GetString(2));
            Assert.Equal(rows[i].Bytes, reader.IsDBNull(3) ? null : reader.GetFieldValue<byte[]>(3));
            result.Add(System.Text.Json.JsonSerializer.Serialize(Enumerable.Range(0,4).Select(j => Cell(reader,j))));
        }
        Assert.False(await reader.ReadAsync());
        return result;
    }

    [Fact]
    public async Task LiteralAndFixedWidths()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await conn.OpenAsync();
        string longValue = new string('a',3999) + "😀";
        await using var cmd = new SqlCommand($"SELECT N'😀' AS pair, CAST(N'ab' AS NCHAR(4)) AS fixedtext, CAST(0x1234 AS BINARY(2)) AS bytesval, N'{longValue}' AS wide",conn);
        await using var reader = await cmd.ExecuteReaderAsync();
        Assert.True(await reader.ReadAsync());
        Assert.Equal(2,reader.GetColumnSchema()[0].ColumnSize);
        Assert.Equal("nchar",reader.GetDataTypeName(1));
        Assert.Equal("binary",reader.GetDataTypeName(2));
        Assert.Equal("😀",reader.GetString(0));
        Assert.Equal("ab  ",reader.GetString(1));
        Assert.Equal(new byte[] { 0x12,0x34 },reader.GetFieldValue<byte[]>(2));
        Assert.Equal(longValue,reader.GetString(3));
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task RebindAcrossLengthsAndNulls(bool prepare)
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await BoundedParameters(local, prepare);
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        Assert.Equal(await BoundedParameters(reference, prepare), actual);
    }

    [Fact]
    public async Task MoneyWireRoundTrip()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        await Check(local);
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        await Check(reference);

        static async Task Check(SqlConnection conn)
        {
            await using var cmd = new SqlCommand("SELECT @m AS large_amount, @s AS small_amount", conn);
            var m = cmd.Parameters.Add("@m", SqlDbType.Money);
            var s = cmd.Parameters.Add("@s", SqlDbType.SmallMoney);
            foreach (var pair in new[] { (-922337203685477.5808m, -214748.3648m), (922337203685477.5807m, 214748.3647m), (-0.0001m, 0.0001m) })
            {
                m.Value = pair.Item1;
                s.Value = pair.Item2;
                await using var reader = await cmd.ExecuteReaderAsync();
                Assert.True(await reader.ReadAsync());
                Assert.Equal("money", reader.GetDataTypeName(0));
                Assert.Equal("smallmoney", reader.GetDataTypeName(1));
                Assert.Equal(pair.Item1, reader.GetDecimal(0));
                Assert.Equal(pair.Item2, reader.GetDecimal(1));
            }
        }
    }
}
