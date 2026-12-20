using System.Data.Common;
using System.Globalization;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private sealed class Lot(int id, int units, decimal cost)
    {
        public readonly int Id = id;
        public int Units = units;
        public readonly decimal Cost = cost;
    }

    private static async Task FifoCost(SqlConnection conn, List<string> events)
    {
        await Execute(conn, """
            CREATE TABLE dbo.WarehouseFlow(sku INT NOT NULL, movement INT PRIMARY KEY,
                qty INT NOT NULL, unit_cost DECIMAL(16,4) NULL)
            """);
        foreach (int seed in new[] { 7433, 11933, 27017 })
        {
            var random = new Random(seed);
            int id = 0;
            var data = new List<string>();
            var expected = new List<(int, int, int, int, decimal, decimal)>();
            for (int sku=1; sku<=4; sku++)
            {
                var stock = new Queue<Lot>();
                int balance = 0;
                decimal cumulative = 0;
                for (int step=0; step<40; step++)
                {
                    id++;
                    if (balance==0 || (step%8!=7 && random.Next(2)==0))
                    {
                        int units = random.Next(1,50);
                        decimal cost = random.NextInt64(1,9_999_999_999_999_999L) / 10000m;
                        stock.Enqueue(new Lot(id, units, cost));
                        balance += units;
                        data.Add($"({sku},{id},{units},{cost.ToString("F4",CultureInfo.InvariantCulture)})");
                    }
                    else
                    {
                        int needed = step%8==7 ? balance : random.Next(1,balance+1);
                        balance -= needed;
                        data.Add($"({sku},{id},-{needed},NULL)");
                        while (needed>0)
                        {
                            var lot = stock.Peek();
                            int used = Math.Min(needed,lot.Units);
                            decimal amount = used * lot.Cost;
                            cumulative += amount;
                            expected.Add((sku,id,lot.Id,used,amount,cumulative));
                            needed -= used;
                            lot.Units -= used;
                            if (lot.Units==0) stock.Dequeue();
                        }
                    }
                }
            }
            // Disturb physical insertion order while keeping the modeled sequence.
            var rows = data.ToArray();
            random.Shuffle(rows);
            await Execute(conn, "DELETE FROM dbo.WarehouseFlow");
            Assert.Equal(data.Count,await Execute(conn, "INSERT dbo.WarehouseFlow VALUES "+string.Join(",",rows)));
            await using var cmd = new SqlCommand(Workload("fifo_cost.sql"),conn);
            await using var reader = await cmd.ExecuteReaderAsync();
            var schema = reader.GetColumnSchema().Select(c => new {
                c.ColumnName,c.DataTypeName,c.NumericPrecision,c.NumericScale,c.AllowDBNull
            }).ToArray();
            Assert.Equal(24,schema[4].NumericPrecision);
            Assert.Equal(4,schema[4].NumericScale);
            Assert.Equal(38,schema[5].NumericPrecision);
            Assert.Equal(4,schema[5].NumericScale);
            events.Add(JsonSerializer.Serialize(new { seed, schema }));
            int index = 0;
            while (await reader.ReadAsync())
            {
                var actual = (reader.GetInt32(0),reader.GetInt32(1),reader.GetInt32(2),
                    reader.GetInt32(3),reader.GetDecimal(4),reader.GetDecimal(5));
                Assert.True(index<expected.Count && expected[index]==actual,
                    $"FIFO seed {seed}, row {index}, expected {expected.ElementAtOrDefault(index)}, actual {actual}");
                events.Add(JsonSerializer.Serialize(Enumerable.Range(0,6).Select(i=>Cell(reader,i))));
                index++;
            }
            Assert.Equal(expected.Count,index);
        }
    }
}
