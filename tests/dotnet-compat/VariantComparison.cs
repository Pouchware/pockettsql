using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task VariantComparison()
    {
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();

        static async Task<string[]> Read(SqlConnection db)
        {
            await Execute(db, "CREATE TABLE #V(id int, v sql_variant)");
            string[] values = [
                "10", "2", "CAST(2 AS bigint)", "CAST(2 AS decimal(6,2))",
                "CAST(2 AS float)", "CAST(-1 AS real)", "'2'", "N'2'", "'a'", "'A '",
                "0x02", "NULL", "CAST(1 AS bit)", "CAST('20250101' AS date)",
                "CAST('00000000-0000-0000-0000-000000000001' AS uniqueidentifier)",
                "CAST('23:59' AS time)", "CAST('18000101' AS date)", "CAST('20250101' AS datetime2)",
                "CAST(2 AS money)", "CAST(-5 AS decimal(4,1))", "CAST(0 AS float)", "CAST(2 AS real)",
                "0x0200", "CAST('2025-01-01T03:00:00+03:00' AS datetimeoffset(7))",
                "CAST('2025-01-01T00:00:00+00:00' AS datetimeoffset(7))",
                "9007199254740993", "9007199254740992", "CAST(9007199254740992 AS bigint)"
            ];
            // Separate inserts avoid type unification in a multi-row constructor.
            for (int i=0; i<values.Length; i++)
                await Execute(db, $"INSERT #V VALUES({i+1},{values[i]})");
            var events = new List<string>();
            foreach (bool indexed in new[]{ false, true })
            {
                if (indexed) await Execute(db, "CREATE INDEX ix_v ON #V(v)");
                foreach (var sql in new[] {
                    "SELECT id,DENSE_RANK() OVER(ORDER BY v) AS r FROM #V ORDER BY v,id",
                    "SELECT MIN(id) AS first_id,COUNT(*) AS n FROM #V GROUP BY v ORDER BY MIN(id)",
                    "SELECT id FROM #V WHERE v=2 ORDER BY id",
                    Environment.GetEnvironmentVariable("MSSQL_ORACLE_VERSION") is "2022" or "2025"
                        ? "SELECT id FROM #V WHERE v IS NOT DISTINCT FROM 2 ORDER BY id"
                        : "SELECT id FROM #V WHERE v <> 2 ORDER BY id",
                    "SELECT id FROM #V WHERE CASE v WHEN 2 THEN 1 ELSE 0 END=1 ORDER BY id",
                    "SELECT id FROM #V WHERE v=CAST(2 AS float) ORDER BY id",
                    "SELECT id FROM #V WHERE v='A' ORDER BY id",
                    "SELECT id FROM #V WHERE v=9007199254740993 ORDER BY id",
                    "SELECT id FROM #V WHERE 2.00=v ORDER BY id",
                    "SELECT id FROM #V WHERE v IN (2,10) ORDER BY id",
                    "SELECT id FROM #V WHERE v BETWEEN 1 AND 10 ORDER BY id",
                    "SELECT id FROM #V WHERE v IN (SELECT id FROM #V WHERE id=2) ORDER BY id",
                    "SELECT a.id,b.id FROM #V a JOIN #V b ON a.v=b.v WHERE a.id<b.id ORDER BY a.id,b.id",
                    "SELECT COUNT(DISTINCT v) AS n FROM #V",
                    "SELECT id FROM #V WHERE NULLIF(v,2) IS NULL ORDER BY id"
                })
                {
                    await using var cmd = new SqlCommand(sql, db);
                    await using var reader = await cmd.ExecuteReaderAsync();
                    var schema = reader.GetColumnSchema().Select(c => new {
                        c.ColumnName,c.DataTypeName,c.NumericPrecision,c.NumericScale,c.ColumnSize,c.AllowDBNull
                    }).ToArray();
                    var rows = new List<object?[]>();
                    while (await reader.ReadAsync())
                        rows.Add(Enumerable.Range(0,reader.FieldCount).Select(i=>Cell(reader,i)).ToArray());
                    Assert.False(await reader.NextResultAsync());
                    events.Add(JsonSerializer.Serialize(new {indexed,sql,schema,rows}));
                }
            }
            return events.ToArray();
        }
        var expected = await Read(reference);
        var actual = await Read(local);
        for (int i=0; i<expected.Length; i++)
            if (expected[i]!=actual[i]) log.WriteLine($"reference {expected[i]} local {actual[i]}");
        Assert.Equal(expected,actual);
    }

    [Fact]
    public async Task VariantUniqueKeys()
    {
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();

        static async Task<string[]> Read(SqlConnection db)
        {
            await Execute(db, "CREATE TABLE #U(a int NULL, v sql_variant NULL)");
            await Execute(db, "CREATE UNIQUE INDEX ix ON #U(a,v)");
            var events = new List<string>();
            foreach (var a in new[] {"NULL", "1"})
            foreach (var value in new[] {"2", "CAST(2 AS bigint)", "CAST(2 AS decimal(6,2))",
                "CAST(2 AS float)", "'A'", "N'a '", "NULL", "NULL"})
            {
                await using var insert = new SqlCommand($"INSERT #U VALUES({a},{value})",db);
                try { events.Add($"rows={await insert.ExecuteNonQueryAsync()}"); }
                catch (SqlException e)
                {
                    events.Add(string.Join(",", e.Errors.Cast<SqlError>()
                        .Select(error => $"{error.Number}/{error.Class}/{error.State}")));
                }
                events.Add(await ReadScalarSnapshot(db,"SELECT COUNT(*) AS n FROM #U"));
            }
            return events.ToArray();
        }
        Assert.Equal(await Read(reference), await Read(local));
    }
}
