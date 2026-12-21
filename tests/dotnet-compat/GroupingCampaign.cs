using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task GroupingCampaign(SqlConnection conn, List<string> events)
    {
        await Execute(conn, """
            CREATE TABLE dbo.ShiftOutput(
                plant INT NOT NULL, line INT NULL, shift_no INT NOT NULL,
                units INT NOT NULL, cents DECIMAL(16,0) NOT NULL)
            """);
        foreach (var seed in new[] { 1291, 6977, 17443 })
        {
            var random = new Random(seed);
            var input = Enumerable.Range(0, 120).Select(i => new {
                Plant = random.Next(1, 4),
                Line = i % 5 == 0 ? (int?)null : random.Next(1, 5),
                Shift = random.Next(1, 4),
                Units = random.Next(0, 1000),
                Cents = random.NextInt64(-9000000000000000, 9000000000000000)
            }).ToArray();
            var values = input.Select(r => FormattableString.Invariant(
                $"({r.Plant},{r.Line?.ToString() ?? "NULL"},{r.Shift},{r.Units},{r.Cents})")).ToArray();
            random.Shuffle(values);
            await Execute(conn, "DELETE FROM dbo.ShiftOutput");
            Assert.Equal(input.Length, await Execute(conn,
                "INSERT dbo.ShiftOutput VALUES " + string.Join(",", values)));

            // Independent LINQ model. Missing dimensions and genuine NULLs
            // are distinguished by the grouping mask, even for COUNT(line).
            var expected = Enumerable.Range(0, 8).SelectMany(mask =>
                input.GroupBy(r => new {
                    Plant = (mask & 4) == 0 ? r.Plant : (int?)null,
                    Line = (mask & 2) == 0 ? r.Line : null,
                    Shift = (mask & 1) == 0 ? r.Shift : (int?)null
                }).OrderBy(g => g.Key.Plant).ThenBy(g => g.Key.Line).ThenBy(g => g.Key.Shift)
                .Select(g => (g.Key.Plant, g.Key.Line, g.Key.Shift, mask, (byte)((mask >> 1) & 1),
                    g.Count(r => r.Line.HasValue), g.Sum(r => r.Units), g.Sum(r => (decimal)r.Cents)))
            ).ToArray();
            await using var cmd = new SqlCommand("""
                SELECT plant,line,shift_no,GROUPING_ID(plant,line,shift_no) AS mask,
                       GROUPING(line) AS all_lines, COUNT(line) AS assigned,
                       SUM(units) AS units, SUM(cents) AS balance,
                       ROW_NUMBER() OVER (PARTITION BY GROUPING_ID(plant,line,shift_no)
                                          ORDER BY plant,line,shift_no) AS position_in_level,
                       SUM(SUM(units)) OVER (PARTITION BY GROUPING_ID(plant,line,shift_no)) AS level_units
                FROM dbo.ShiftOutput GROUP BY CUBE(plant,line,shift_no)
                ORDER BY mask,plant,line,shift_no
                """, conn);
            await using var reader = await cmd.ExecuteReaderAsync();
            var schema = reader.GetColumnSchema().Select(c => new {
                c.ColumnName, c.DataTypeName, c.NumericPrecision, c.NumericScale, c.AllowDBNull, c.ColumnSize
            }).ToArray();
            events.Add(JsonSerializer.Serialize(new { seed, schema }));
            int? Key(int i) => reader.IsDBNull(i) ? null : reader.GetInt32(i);
            var index = 0;
            long[] positions = new long[8];
            var totalUnits = input.Sum(row => row.Units);
            while (await reader.ReadAsync())
            {
                var actual = (Key(0), Key(1), Key(2), reader.GetInt32(3), reader.GetByte(4),
                    reader.GetInt32(5), reader.GetInt32(6), reader.GetDecimal(7));
                Assert.True(index < expected.Length && expected[index] == actual,
                    $"CUBE seed {seed}, row {index}, expected {expected.ElementAtOrDefault(index)}, actual {actual}");
                Assert.Equal(++positions[reader.GetInt32(3)], reader.GetInt64(8));
                Assert.Equal(totalUnits, reader.GetInt32(9));
                events.Add(JsonSerializer.Serialize(Enumerable.Range(0, reader.FieldCount).Select(i => Cell(reader, i))));
                index++;
            }
            Assert.Equal(expected.Length, index);
        }
    }
}
