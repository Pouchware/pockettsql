using System.Data;
using System.Data.SqlTypes;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task GuidOrdering(SqlConnection conn, List<string> events)
    {
        await Execute(conn, "CREATE TABLE dbo.GuidKeys (id INT PRIMARY KEY, g UNIQUEIDENTIFIER NOT NULL)");
        foreach (var seed in new[] { 3733, 5857, 10601 })
        {
            var rng = new Random(seed);
            var inputs = new Guid[64];
            for (int i=0; i<inputs.Length; ++i)
            {
                byte[] bytes = new byte[16];
                if (i<16) bytes[i] = 1;
                else rng.NextBytes(bytes);
                inputs[i] = new Guid(bytes);
            }
            rng.Shuffle(inputs);
            var ordered = inputs.OrderBy(g => new SqlGuid(g)).ToArray();
            await Execute(conn, "DELETE FROM dbo.GuidKeys");
            var rows = inputs.Select((g,i) => $"({i},'{g:D}')");
            Assert.Equal(inputs.Length, await Execute(conn,"INSERT dbo.GuidKeys VALUES "+string.Join(",",rows)));
            foreach (var order in new[] { "g", "k", "1" })
            {
                await using var cmd = new SqlCommand($"""
                    SELECT g AS k, ROW_NUMBER() OVER (ORDER BY g) AS rn,
                        MIN(g) OVER () AS lo, MAX(g) OVER () AS hi
                    FROM dbo.GuidKeys ORDER BY {order}
                    """,conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                int row = 0;
                while (await reader.ReadAsync())
                {
                    Assert.Equal(ordered[row], reader.GetGuid(0));
                    Assert.Equal(row+1L, reader.GetInt64(1));
                    Assert.Equal(ordered[0],reader.GetGuid(2));
                    Assert.Equal(ordered[^1],reader.GetGuid(3));
                    events.Add(JsonSerializer.Serialize(new {seed,order,row,key=reader.GetGuid(0)}));
                    row++;
                }
                Assert.Equal(inputs.Length,row);
            }
            foreach (var hint in new[] { "HASH", "MERGE", "LOOP" })
            {
                await using var joined = new SqlCommand($"""
                    SELECT a.g FROM dbo.GuidKeys a JOIN dbo.GuidKeys b ON a.id=b.id
                    ORDER BY a.g OPTION ({hint} JOIN)
                    """,conn);
                await using var reader = await joined.ExecuteReaderAsync();
                var actual = new List<Guid>();
                while (await reader.ReadAsync()) actual.Add(reader.GetGuid(0));
                events.Add(JsonSerializer.Serialize(new { seed, hint, actual }));
                Assert.Equal(ordered,actual);
            }
            await using var range = new SqlCommand(
                "SELECT g FROM dbo.GuidKeys WHERE g>=@lo AND g<@hi ORDER BY g DESC",conn);
            range.Parameters.Add("@lo",SqlDbType.UniqueIdentifier).Value = ordered[7];
            range.Parameters.Add("@hi",SqlDbType.UniqueIdentifier).Value = ordered[51];
            await using var found = await range.ExecuteReaderAsync();
            var keys = new List<Guid>();
            while (await found.ReadAsync()) keys.Add(found.GetGuid(0));
            Assert.Equal(ordered[7..51].Reverse(),keys);
            events.Add(JsonSerializer.Serialize(keys));
        }
    }
}
