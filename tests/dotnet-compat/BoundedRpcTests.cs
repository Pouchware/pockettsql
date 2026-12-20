using System.Data;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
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
            ("a\0b","a\0b",new byte[] {0})
        };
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
}
