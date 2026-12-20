using System.Data.Common;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task TemporalWireScales()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await Check(local);
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        await Check(reference);

        static async Task Check(SqlConnection conn)
        {
            await using (var legacy = new SqlCommand("""
                SELECT CAST('1899-12-31T23:59:59.997' AS datetime) AS d,
                       CAST('2079-06-06T23:59:00' AS smalldatetime) AS sd,
                       CAST('2024-02-29T23:59:29.999' AS smalldatetime) AS rollover,
                       CAST('2024-02-29T12:00:00.007' AS datetime) AS rounded
                """, conn))
            await using (var rows = await legacy.ExecuteReaderAsync())
            {
                Assert.True(await rows.ReadAsync());
                Assert.Equal("datetime", rows.GetDataTypeName(0));
                Assert.Equal("smalldatetime", rows.GetDataTypeName(1));
                Assert.Equal(new DateTime(1899,12,31,23,59,59,997), rows.GetDateTime(0));
                Assert.Equal(new DateTime(2079,6,6,23,59,0), rows.GetDateTime(1));
                Assert.Equal(new DateTime(2024,3,1), rows.GetDateTime(2));
                Assert.Equal(new DateTime(2024,2,29,12,0,0,7), rows.GetDateTime(3));
            }
            await using var rpc = new SqlCommand("SELECT @dto AS dto", conn);
            var parameter = rpc.Parameters.Add("@dto", System.Data.SqlDbType.DateTimeOffset);
            parameter.Scale = 7;
            foreach (int minutes in new[] { 345, -210, 840, -840 })
            {
                var original = new DateTimeOffset(2024,3,1,0,2,3,TimeSpan.FromMinutes(minutes)).AddTicks(1234567);
                parameter.Value = original;
                var actual = Assert.IsType<DateTimeOffset>(await rpc.ExecuteScalarAsync());
                Assert.Equal(original.DateTime, actual.DateTime);
                Assert.Equal(original.Offset, actual.Offset);
            }
            for (int scale = 0; scale <= 7; scale++)
            {
                string frac = scale == 0 ? "" : "." + "1234567"[..scale];
                string stamp = "2024-02-29T01:02:03" + frac;
                var expected = new DateTime(2024,2,29,1,2,3).AddTicks(
                    int.Parse("1234567"[..scale].PadRight(7, '0')));
                await using var cmd = new SqlCommand($"""
                    SELECT CAST('{stamp}' AS datetime2({scale})) AS d,
                           CAST('{stamp}-03:30' AS datetimeoffset({scale})) AS dto,
                           CAST('01:02:03{frac}' AS time({scale})) AS t,
                           CAST(NULL AS datetime2({scale})) AS n, 42 AS sentinel
                    """, conn);
                await using var r = await cmd.ExecuteReaderAsync();
                Assert.True(await r.ReadAsync());
                var columns = r.GetColumnSchema();
                for (int i = 0; i < 4; i++) Assert.Equal(scale, columns[i].NumericScale);
                Assert.Equal(expected, r.GetDateTime(0));
                var dto = r.GetDateTimeOffset(1);
                Assert.Equal(expected, dto.DateTime);
                Assert.Equal(TimeSpan.FromMinutes(-210), dto.Offset);
                Assert.Equal(expected.TimeOfDay, r.GetTimeSpan(2));
                Assert.True(r.IsDBNull(3));
                Assert.Equal(42, r.GetInt32(4));
            }
        }
    }
}
