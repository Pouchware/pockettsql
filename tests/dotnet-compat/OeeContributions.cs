using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task OeeContributions()
    {
        static string Isolate(string sql) => sql.Replace("ShiftPlan", "#ShiftPlan").Replace("Stops", "#Stops");
        var report = Isolate(Workload("oee.sql"));
        var split = report.IndexOf(", Downtime AS", StringComparison.Ordinal);
        Assert.True(split > 0);
        var trace = report[..split] + """

            SELECT ShiftId,A,B,PrevEnd FROM Covered ORDER BY ShiftId,A,B,PrevEnd
            """;

        async Task<List<(string label, string rows)>> Run(SqlConnection conn)
        {
            await Execute(conn, Isolate(Workload("oee_setup.sql")));
            var results = new List<(string label, string rows)>();
            async Task Capture(string label, string query)
            {
                await using var cmd = new SqlCommand(query,conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                var rows = new List<object?[]>();
                while (await reader.ReadAsync())
                    rows.Add(Enumerable.Range(0,reader.FieldCount).Select(i => Cell(reader,i)).ToArray());
                Assert.NotEmpty(rows);
                results.Add((label, JsonSerializer.Serialize(rows)));
            }
            async Task Snapshot(string label)
            {
                await Capture(label + " coverage", trace);
                await Capture(label + " report", report);
            }
            await Snapshot("base");
            for (int id = 1; id <= 7; id++)
            {
                await Execute(conn, $"BEGIN TRAN; DELETE FROM #Stops WHERE EventId={id}");
                try { await Snapshot($"without {id}"); }
                finally { await Execute(conn,"ROLLBACK"); }
            }
            for (int id = 1; id <= 7; id++)
            {
                var coverageChanged = results[0].rows != results[2*id].rows;
                var reportChanged = results[1].rows != results[2*id+1].rows;
                Assert.Equal(id != 7, coverageChanged);
                Assert.Equal(id != 3 && id != 7, reportChanged);
            }
            return results;
        }

        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await Run(local);
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        Assert.Equal(await Run(reference), actual);
    }
}
