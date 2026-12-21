using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task MergeImageAvailability()
    {
        async Task<List<string>> Run(SqlConnection conn)
        {
            await Execute(conn, "CREATE TABLE #images(k int PRIMARY KEY, v int NOT NULL)");
            var results = new List<string>();
            foreach (var actions in new[] {
                "WHEN MATCHED THEN UPDATE SET v=s.v",
                "WHEN MATCHED THEN DELETE",
                "WHEN NOT MATCHED THEN INSERT VALUES(s.k,s.v)",
                "WHEN NOT MATCHED BY SOURCE THEN DELETE",
                "WHEN MATCHED THEN UPDATE SET v=s.v WHEN NOT MATCHED BY SOURCE THEN DELETE",
                "WHEN MATCHED THEN UPDATE SET v=s.v WHEN NOT MATCHED THEN INSERT VALUES(s.k,s.v)"
            })
            {
                await Execute(conn, "DELETE FROM #images; INSERT #images VALUES(1,9),(2,8)");
                await using var cmd = new SqlCommand($"""
                    MERGE #images AS t USING (VALUES(1,3),(3,5)) AS s(k,v) ON t.k=s.k
                    {actions} OUTPUT s.k AS src,inserted.k AS ins,deleted.k AS del;
                    """,conn);
                try
                {
                    await using var reader = await cmd.ExecuteReaderAsync();
                    var schema = reader.GetColumnSchema().Select(c => new {c.ColumnName,c.AllowDBNull,c.DataTypeName}).ToArray();
                    var rows = new List<string>();
                    while (await reader.ReadAsync())
                        rows.Add(JsonSerializer.Serialize(Enumerable.Range(0,3).Select(i=>Cell(reader,i))));
                    rows.Sort(StringComparer.Ordinal);
                    results.Add(JsonSerializer.Serialize(new {actions,schema,rows}));
                }
                catch (SqlException e)
                {
                    results.Add(JsonSerializer.Serialize(new {actions,e.Number,e.Class,e.State}));
                }
                await using var check = new SqlCommand("SELECT k,v FROM #images ORDER BY k",conn);
                await using var state = await check.ExecuteReaderAsync();
                while (await state.ReadAsync()) results.Add($"{state.GetInt32(0)},{state.GetInt32(1)}");
            }
            return results;
        }
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        var expected = await Run(reference);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await Run(local);
        foreach (var e in expected) log.WriteLine("reference " + e);
        foreach (var e in actual) log.WriteLine("local " + e);
        Assert.Equal(expected,actual);
    }
}
