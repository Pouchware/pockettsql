using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(1729)]
    [InlineData(40403)]
    [InlineData(90001)]
    public async Task OeeIntervalCampaign(int seed)
    {
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await reference.OpenAsync();
        await VerifyReference(reference);
        await local.OpenAsync();
        static string Isolate(string sql) => sql.Replace("ShiftPlan", "#ShiftPlan").Replace("Stops", "#Stops");
        var setup = Isolate(Workload("oee_setup.sql"));
        var report = Isolate(Workload("oee.sql"));
        var split = report.IndexOf(", Downtime AS", StringComparison.Ordinal);
        Assert.True(split > 0);
        var covered = report[..split].Replace("SELECT ShiftId, A, B,", "SELECT ShiftId, EventId, A, B,")
            + " SELECT ShiftId,EventId,A,B,PrevEnd FROM Covered ORDER BY ShiftId,A,EventId";
        await Execute(reference, setup);
        await Execute(local, setup);

        // Keep the same prepared handle through every replacement of the
        // event dataset. Vary the visible prefix without changing SQL text.
        async Task<SqlCommand> Prepare(SqlConnection conn)
        {
            string query = report.Replace("s.MachineId = e.MachineId",
                "s.MachineId = e.MachineId AND e.EventId <= @through");
            Assert.NotEqual(report, query);
            var cmd = new SqlCommand(query, conn);
            cmd.Parameters.Add("@through", System.Data.SqlDbType.Int).Value = 0;
            await cmd.PrepareAsync();
            return cmd;
        }
        await using var expectedPlan = await Prepare(reference);
        await using var localPlan = await Prepare(local);

        async Task<List<string>> Observe(SqlConnection conn, string[] events, int cutoff)
        {
            await Execute(conn, "DELETE FROM #Stops");
            var results = new List<string>();
            if (events.Length > 0)
                results.Add("insert " + await Execute(conn, "INSERT #Stops VALUES " + string.Join(",", events)));
            async Task<List<string>> Read(SqlCommand cmd)
            {
                await using var reader = await cmd.ExecuteReaderAsync();
                var columns = reader.GetColumnSchema().Select(c => new {
                    c.ColumnName, c.DataTypeName, c.ColumnSize, c.NumericPrecision, c.NumericScale, c.AllowDBNull
                });
                var snapshot = new List<string> { JsonSerializer.Serialize(columns) };
                while (await reader.ReadAsync())
                    snapshot.Add(JsonSerializer.Serialize(Enumerable.Range(0, reader.FieldCount).Select(i => Cell(reader, i))));
                Assert.False(await reader.NextResultAsync());
                return snapshot;
            }
            await using var trace = new SqlCommand(covered, conn);
            results.AddRange(await Read(trace));
            await using var direct = new SqlCommand(report, conn);
            var baseline = await Read(direct);
            results.AddRange(baseline);
            var plan = conn == reference ? expectedPlan : localPlan;
            foreach (int through in new[] { cutoff, 0, int.MaxValue })
            {
                plan.Parameters[0].Value = through;
                var snapshot = await Read(plan);
                if (conn == reference && through == int.MaxValue)
                {
                    Assert.Equal(4, snapshot.Count);
                    Assert.Equal(baseline, snapshot);
                }
                results.AddRange(snapshot);
            }
            return results;
        }

        var random = new Random(seed);
        var boundary = new DateTime(2025, 4, 2, 6, 0, 0);
        static string Stamp(DateTime date) => "'" + date.ToString("yyyy-MM-ddTHH:mm:ss", System.Globalization.CultureInfo.InvariantCulture) + "'";
        for (int trial = 0; trial < 8; trial++)
        {
            var events = Enumerable.Range(1, random.Next(8, 45)).Select(id => {
                int machine = random.Next(4) == 0 ? 43 : 42;
                var start = boundary.AddSeconds(random.Next(3) switch {
                    0 => random.Next(-2, 3), 1 => random.Next(-900, 901), _ => random.Next(-30000, 30001)
                });
                string end = random.Next(10) == 0 ? "NULL" : Stamp(start.AddSeconds(random.Next(1, 3601)));
                return $"({id},{machine},{Stamp(start)},{end})";
            }).ToArray();
            int cutoff = events.Length / 2;
            var expected = await Observe(reference, events, cutoff);
            var actual = await Observe(local, events, cutoff);
            if (expected.SequenceEqual(actual)) continue;
            // Preserve event ids and their ORDER BY tie breakers while reducing.
            for (int chunk = events.Length; chunk >= 1; chunk /= 2)
            for (int i = 0; i + chunk <= events.Length;)
            {
                var subset = events.Take(i).Concat(events.Skip(i + chunk)).ToArray();
                var a = await Observe(reference, subset, cutoff);
                var b = await Observe(local, subset, cutoff);
                if (a.SequenceEqual(b)) { i += chunk; continue; }
                events = subset;
                expected = a;
                actual = b;
            }
            log.WriteLine($"seed={seed} trial={trial} cutoff={cutoff} input={string.Join(",", events)}");
            Assert.Equal(expected, actual);
        }
    }
}
