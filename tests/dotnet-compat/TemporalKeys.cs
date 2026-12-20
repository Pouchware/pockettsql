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
}
