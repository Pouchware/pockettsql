using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task OffsetKeys(SqlConnection conn, List<string> events)
    {
        await Execute(conn, """
            CREATE TABLE dbo.OffsetKeys(id INT PRIMARY KEY, stamp DATETIMEOFFSET(7) NOT NULL);
            CREATE TABLE dbo.OffsetUnique(id INT PRIMARY KEY, stamp DATETIMEOFFSET(7) NOT NULL);
            CREATE UNIQUE INDEX ix_clock ON dbo.OffsetUnique(stamp);
            """);
        int[] offsets = [-840,-480,-210,0,60,330,345,765,840];
        foreach (int seed in new[] { 6029, 7127, 8221 })
        {
            var rng = new Random(seed);
            var instants = new List<DateTimeOffset>();
            var midnight = new DateTimeOffset(2024,3,1,0,0,0,TimeSpan.Zero);
            foreach (int step in new[] { -1,0,1,10000,20000,9999999 })
            {
                var utc = midnight.AddTicks(step);
                foreach (int minutes in offsets)
                    instants.Add(utc.ToOffset(TimeSpan.FromMinutes(minutes)));
            }
            var items = instants.ToArray();
            rng.Shuffle(items);
            var values = items.Select((t,i)=>FormattableString.Invariant($"({i},'{t:O}')"));
            await Execute(conn, "DELETE FROM dbo.OffsetKeys; DELETE FROM dbo.OffsetUnique");
            await Execute(conn, "INSERT dbo.OffsetKeys VALUES "+string.Join(",",values));
            var sorted = items.Select((t,i)=>(t,i)).OrderBy(x=>x.t.UtcTicks).ThenBy(x=>x.i).ToList();
            await using (var cmd = new SqlCommand("""
                SELECT id,stamp,DENSE_RANK() OVER(ORDER BY stamp) AS pos,
                       COUNT(*) OVER(PARTITION BY stamp) AS peers
                FROM dbo.OffsetKeys ORDER BY stamp,id
                """,conn))
            await using (var reader = await cmd.ExecuteReaderAsync())
            {
                int index=0;
                while (await reader.ReadAsync())
                {
                    var (expected,id) = sorted[index];
                    Assert.Equal(id, reader.GetInt32(0));
                    Assert.True(expected.EqualsExact(reader.GetDateTimeOffset(1)));
                    Assert.Equal(index/offsets.Length + 1L,reader.GetInt64(2));
                    Assert.Equal(offsets.Length,reader.GetInt32(3));
                    events.Add(JsonSerializer.Serialize(new {seed,id,stamp=Cell(reader,1),rank=Cell(reader,2),peers=Cell(reader,3)}));
                    index++;
                }
                Assert.Equal(sorted.Count,index);
            }
            await using (var cmd = new SqlCommand(
                "SELECT COUNT(DISTINCT stamp) FROM dbo.OffsetKeys",conn))
                Assert.Equal(6,await cmd.ExecuteScalarAsync());
            int first = sorted[0].i, duplicate = sorted[1].i;
            await Execute(conn,$"INSERT dbo.OffsetUnique SELECT id,stamp FROM dbo.OffsetKeys WHERE id={first}");
            var error = await Assert.ThrowsAsync<SqlException>(() => Execute(conn,
                $"INSERT dbo.OffsetUnique SELECT id,stamp FROM dbo.OffsetKeys WHERE id={duplicate}"));
            Assert.Equal(2601,error.Number);
            events.Add(JsonSerializer.Serialize(new {seed,error.Number,error.Class,error.State}));
        }
    }
}
