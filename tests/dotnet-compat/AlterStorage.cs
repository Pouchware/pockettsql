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
}
