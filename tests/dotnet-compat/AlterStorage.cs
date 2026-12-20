using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task AlterStorage(SqlConnection conn, string contenderConnection, List<string> events)
    {
        const string alter = "ALTER TABLE dbo.MetricStorage ALTER COLUMN v BIGINT NULL";
        const string select = "SELECT v FROM dbo.MetricStorage ORDER BY v, id";
        await Execute(conn, """
            CREATE TABLE dbo.MetricStorage (id INT PRIMARY KEY, v NVARCHAR(40) NULL);
            INSERT dbo.MetricStorage VALUES (1,N'02'),(2,N'10'),(3,N'9007199254740993'),(4,NULL),(5,N'bad');
            """);
        async Task Observe(SqlCommand command, object?[] expected)
        {
            await using var reader = await command.ExecuteReaderAsync();
            var column = Assert.Single(reader.GetColumnSchema());
            var rows = new List<object?>();
            while (await reader.ReadAsync()) rows.Add(Cell(reader, 0));
            Assert.Equal(expected, rows.ToArray());
            events.Add(JsonSerializer.Serialize(new {
                column.ColumnName, column.DataTypeName, column.ColumnSize, column.AllowDBNull, rows
            }));
        }

        var error = await Assert.ThrowsAsync<SqlException>(() => Execute(conn, alter));
        events.Add(JsonSerializer.Serialize(error.Errors.Cast<SqlError>()
            .Select(e => new { e.Number, e.Class, e.State })));
        await using var query = new SqlCommand(select, conn);
        await Observe(query, [null, "02", "10", "9007199254740993", "bad"]);
        await Execute(conn, "DELETE FROM dbo.MetricStorage WHERE id=5");
        await Execute(conn, "BEGIN TRAN");
        await Execute(conn, alter);
        await Observe(query, [null, 2L, 10L, 9007199254740993L]);
        await Execute(conn, "ROLLBACK TRAN");
        await Observe(query, [null, "02", "10", "9007199254740993"]);
        await Execute(conn, alter);
        await Execute(conn, "INSERT dbo.MetricStorage VALUES (6,3)");
        await using var second = new SqlConnection(contenderConnection);
        await second.OpenAsync();
        await using var reread = new SqlCommand(select, second);
        await Observe(reread, [null, 2L, 3L, 10L, 9007199254740993L]);
    }

    private static async Task AlterKeys(SqlConnection conn, List<string> events)
    {
        await Execute(conn, """
            CREATE TABLE dbo.Rekey (id INT PRIMARY KEY, flag INT NULL, label INT NULL);
            CREATE TABLE dbo.DirectKeys (id INT PRIMARY KEY, flag BIT NULL, label NVARCHAR(24) NULL);
            """);
        foreach (int seed in new[] { 5249, 7133, 8903 })
        {
            var rng = new Random(seed);
            int?[] data = [null, 0, 1, 2, 10, -1, -10, int.MaxValue,
                .. Enumerable.Range(0, 24).Select(_ => (int?)rng.Next(-999999, 999999))];
            var rows = string.Join(",", data.Select((n, i) => {
                string v = n?.ToString(System.Globalization.CultureInfo.InvariantCulture) ?? "NULL";
                return $"({i},{v},{v})";
            }));
            await Execute(conn, "BEGIN TRAN");
            try
            {
                await Execute(conn, $"INSERT dbo.DirectKeys VALUES {rows}");
                await Execute(conn, $"INSERT dbo.Rekey VALUES {rows}");
                await Execute(conn, "ALTER TABLE dbo.Rekey ALTER COLUMN flag BIT NULL");
                await Execute(conn, "ALTER TABLE dbo.Rekey ALTER COLUMN label NVARCHAR(24) NULL");
                foreach (string template in new[] {
                    "SELECT id,flag,label FROM dbo.{0} ORDER BY label,id",
                    "SELECT flag,COUNT(*) AS n FROM dbo.{0} GROUP BY flag ORDER BY flag",
                    "SELECT id FROM dbo.{0} WHERE flag=1 ORDER BY id"
                })
                {
                    async Task<string> Snapshot(string table)
                    {
                        await using var cmd = new SqlCommand(string.Format(template, table), conn);
                        await using var reader = await cmd.ExecuteReaderAsync();
                        var columns = reader.GetColumnSchema().Select(c => new {
                            c.ColumnName, c.DataTypeName, c.ColumnSize, c.AllowDBNull,
                            c.NumericPrecision, c.NumericScale
                        }).ToArray();
                        var result = new List<object?[]>();
                        while (await reader.ReadAsync())
                            result.Add(Enumerable.Range(0,reader.FieldCount).Select(i => Cell(reader,i)).ToArray());
                        return JsonSerializer.Serialize(new { seed, template, columns, result });
                    }
                    var direct = await Snapshot("DirectKeys");
                    var altered = await Snapshot("Rekey");
                    Assert.Equal(direct, altered);
                    events.Add(altered);
                }
            }
            finally
            {
                await Execute(conn, "ROLLBACK TRAN");
            }
        }
    }
}
