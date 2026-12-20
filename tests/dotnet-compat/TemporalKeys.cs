using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task MixedTemporalKeys()
    {
        async Task<string[]> Read(SqlConnection connection, bool extrema)
        {
            var queries = new List<string>
            {
                "SELECT CASE WHEN 1=0 THEN CAST('20251212' AS DATE) ELSE CAST('2025-12-12T12:30:01.1234567' AS DATETIME2(7)) END AS stamp",
                "SELECT COALESCE(CAST(NULL AS DATE), CAST('2025-12-12T12:30:01.1234567' AS DATETIME2(7))) AS stamp",
                "SELECT CAST('20251212' AS DATE) AS stamp UNION SELECT CAST('20251212' AS DATETIME2(7))",
                "SELECT CAST('20251212' AS DATETIME2(7)) AS stamp INTERSECT SELECT CAST('20251212' AS DATE)",
                "SELECT CASE WHEN CAST('20251212' AS DATE)=CAST('20251212' AS DATETIME2(7)) THEN 1 ELSE 0 END AS ok",
                "SELECT CASE WHEN CAST('20251212' AS DATETIME2(2))=CAST('20251212' AS DATETIME2(4)) THEN 1 ELSE 0 END AS ok",
                "SELECT CASE WHEN CAST('20251212' AS DATE) IN (CAST('20251212' AS DATETIME2(4))) THEN 1 ELSE 0 END AS ok",
            };
            if (extrema) queries.Add("SELECT LEAST(CAST('20260101' AS DATE), CAST('2025-12-12T12:30:01.1234567' AS DATETIME2(7))) AS stamp");
            var events = new List<string>();
            foreach (var sql in queries)
            {
                await using var cmd = new SqlCommand(sql,connection);
                await using var reader = await cmd.ExecuteReaderAsync();
                var column = Assert.Single(reader.GetColumnSchema());
                Assert.True(await reader.ReadAsync(),sql);
                if (column.ColumnName=="ok") Assert.Equal(1,reader.GetInt32(0));
                else
                {
                    Assert.Equal("datetime2",column.DataTypeName);
                    var day = new DateTime(2025,12,12);
                    var expected = sql.Contains("12:30") ? day.AddHours(12).AddMinutes(30).AddSeconds(1).AddTicks(1234567) : day;
                    Assert.Equal(expected,reader.GetDateTime(0));
                }
                events.Add(JsonSerializer.Serialize(new {
                    sql,column.DataTypeName,column.NumericScale,column.AllowDBNull,cell=Cell(reader,0)
                }));
                Assert.False(await reader.ReadAsync(),sql);
            }
            return events.ToArray();
        }
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var cs = ReferenceConnection();
        var extrema = cs==null || Environment.GetEnvironmentVariable("MSSQL_ORACLE_VERSION") is "2022" or "2025";
        var actual = await Read(local,extrema);
        if (cs==null) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        Assert.Equal(await Read(reference,extrema),actual);
    }

    private static async Task OeeAcrossSchemaChanges(SqlConnection conn,List<string> events)
    {
        async Task<string> Report()
        {
            await using var command = new SqlCommand(Workload("oee.sql"),conn);
            await using var reader = await command.ExecuteReaderAsync();
            var schema = reader.GetColumnSchema().Select(c => new {
                c.ColumnName,c.DataTypeName,c.NumericPrecision,c.NumericScale,c.AllowDBNull
            }).ToArray();
            var rows = new List<object?[]>();
            while (await reader.ReadAsync())
                rows.Add(Enumerable.Range(0,reader.FieldCount).Select(i=>Cell(reader,i)).ToArray());
            Assert.Equal(3,rows.Count);
            Assert.Equal(4200,rows[0][2]);
            // 06:00–06:10 and 13:50–14:00 overlap the second shift.
            Assert.Equal(2 * 10 * 60,rows[1][2]);
            Assert.Equal(0,rows[2][2]);
            return JsonSerializer.Serialize(new {schema,rows});
        }
        var before = await Report();
        events.Add(before);
        await Execute(conn,"BEGIN TRAN");
        try
        {
            // Same instants. Exercise the clipped join, CASE branches, MAX
            // frame, duration arithmetic and exact ratios after every DDL.
            foreach (var alter in new[] {
                "ALTER TABLE Stops ALTER COLUMN StartAt DATETIME2(7) NULL",
                "ALTER TABLE Stops ALTER COLUMN EndAt DATETIME2(2) NULL",
                "ALTER TABLE ShiftPlan ALTER COLUMN EndAt DATETIME2(4) NULL"
            })
            {
                await Execute(conn,alter);
                Assert.Equal(before,await Report());
            }
        }
        finally
        {
            await Execute(conn,"ROLLBACK TRAN");
        }
        Assert.Equal(before,await Report());
    }

    [Theory]
    [InlineData(971)]
    [InlineData(2521)]
    [InlineData(5843)]
    public async Task MidnightConversions(int seed)
    {
        var rng = new Random(seed);
        DateTime[] dates = [DateTime.MinValue, new(1900,2,28),new(2000,2,29),DateTime.MaxValue.Date,
            .. Enumerable.Range(0,12).Select(_=>DateTime.MinValue.AddDays(rng.Next(3652059)))];
        var projections = Enumerable.Range(0,8).Select(scale=>$"CAST(@d AS DATETIME2({scale})) AS dt{scale}");
        var sql = "SELECT "+string.Join(", ",projections)+
            ", CASE WHEN @d=@stamp THEN 1 ELSE 0 END AS same_time";
        async Task<string[]> Check(SqlConnection connection)
        {
            await using var cmd = new SqlCommand(sql,connection);
            var date = cmd.Parameters.Add("@d",System.Data.SqlDbType.Date);
            var stamp = cmd.Parameters.Add("@stamp",System.Data.SqlDbType.DateTime2);
            stamp.Scale = 7;
            var result = new List<string>();
            foreach (var day in dates)
            foreach (int ticks in new[] {0,1})
            {
                date.Value = day;
                stamp.Value = day.AddTicks(ticks);
                await using var reader = await cmd.ExecuteReaderAsync();
                var columns = reader.GetColumnSchema();
                Assert.True(await reader.ReadAsync());
                for (int scale=0;scale<=7;scale++)
                {
                    Assert.Equal("datetime2",columns[scale].DataTypeName);
                    Assert.Equal(scale,columns[scale].NumericScale);
                    Assert.Equal(day,reader.GetDateTime(scale));
                }
                Assert.Equal(1-ticks,reader.GetInt32(8));
                result.Add(JsonSerializer.Serialize(Enumerable.Range(0,9).Select(i=>Cell(reader,i))));
                Assert.False(await reader.ReadAsync());
            }
            return result.ToArray();
        }
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await Check(local);
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        Assert.Equal(await Check(reference),actual);
    }
}
