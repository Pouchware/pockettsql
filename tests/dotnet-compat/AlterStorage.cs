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

    private static async Task AlterConstraints(SqlConnection conn, List<string> events)
    {
        await Execute(conn, """
            CREATE TABLE dbo.Reprice (id INT PRIMARY KEY, v INT NULL, price DECIMAL(12,3));
            INSERT dbo.Reprice VALUES (1,2,1.245),(2,10,1.246);
            ALTER TABLE dbo.Reprice ALTER COLUMN v INT NOT NULL;
            """);
        foreach (var sql in new[] {
            "INSERT dbo.Reprice VALUES (3,NULL,0)",
            "UPDATE dbo.Reprice SET v=NULL WHERE id=1"
        })
        {
            var error = await Assert.ThrowsAsync<SqlException>(() => Execute(conn,sql));
            Assert.Equal(515,error.Number);
            events.Add(JsonSerializer.Serialize(error.Errors.Cast<SqlError>()
                .Select(e => new { e.Number, e.Class, e.State })));
            await using var check = new SqlCommand("SELECT v FROM dbo.Reprice ORDER BY id",conn);
            await using var reader = await check.ExecuteReaderAsync();
            Assert.False(Assert.Single(reader.GetColumnSchema()).AllowDBNull);
            Assert.True(await reader.ReadAsync());
            Assert.Equal(2,reader.GetInt32(0));
            Assert.True(await reader.ReadAsync());
            Assert.Equal(10,reader.GetInt32(0));
            Assert.False(await reader.ReadAsync());
        }
        await Execute(conn, """
            ALTER TABLE dbo.Reprice ALTER COLUMN v INT NULL;
            INSERT dbo.Reprice VALUES (3,NULL,0);
            ALTER TABLE dbo.Reprice ALTER COLUMN price DECIMAL(12,2);
            """);
        await using var cmd = new SqlCommand(
            "SELECT price, COUNT(*) FROM dbo.Reprice WHERE price=1.25 GROUP BY price",conn);
        await using var groups = await cmd.ExecuteReaderAsync();
        Assert.True(await groups.ReadAsync());
        Assert.Equal(1.25m,groups.GetDecimal(0));
        Assert.Equal(2,groups.GetInt32(1));
        events.Add(JsonSerializer.Serialize(new { price = Cell(groups,0), count = Cell(groups,1) }));
        Assert.False(await groups.ReadAsync());
    }

    private static async Task AlterWidthAndDate(SqlConnection conn, List<string> events)
    {
        await Execute(conn, """
            CREATE TABLE dbo.Measurements(id INT PRIMARY KEY, label NVARCHAR(20) NULL,
                payload VARBINARY(8) NULL, measured NVARCHAR(20) NULL);
            INSERT dbo.Measurements VALUES (1,N'😀X',0x010203,N'20240229'), (2,NULL,NULL,N'xx');
            """);
        async Task CaptureRows(bool converted)
        {
            await using var cmd = new SqlCommand(
                "SELECT label,payload,measured FROM dbo.Measurements ORDER BY id", conn);
            await using var reader = await cmd.ExecuteReaderAsync();
            var schema = reader.GetColumnSchema().Select(c => new {
                c.ColumnName, c.DataTypeName, c.ColumnSize, c.AllowDBNull
            }).ToArray();
            events.Add(JsonSerializer.Serialize(schema));
            Assert.True(await reader.ReadAsync());
            Assert.Equal(converted ? "😀X " : "😀X", reader.GetString(0));
            Assert.Equal(converted ? "01020300" : "010203", Cell(reader,1));
            if (converted) Assert.Equal(new DateTime(2024,2,29), reader.GetDateTime(2));
            else Assert.Equal("20240229",reader.GetString(2));
            events.Add(JsonSerializer.Serialize(new[] { Cell(reader,0), Cell(reader,1), Cell(reader,2) }));
            if (!converted)
            {
                Assert.True(await reader.ReadAsync());
                Assert.True(reader.IsDBNull(0));
                Assert.True(reader.IsDBNull(1));
                Assert.Equal("xx", reader.GetString(2));
            }
            Assert.False(await reader.ReadAsync());
        }
        foreach (var spec in new[] { "label NVARCHAR(2)", "measured DATE" })
        {
            var error = await Assert.ThrowsAsync<SqlException>(() =>
                Execute(conn, $"ALTER TABLE dbo.Measurements ALTER COLUMN {spec} NULL"));
            events.Add(JsonSerializer.Serialize(error.Errors.Cast<SqlError>()
                .Select(e => new { e.Number, e.Class, e.State })));
            await CaptureRows(false);
        }
        await Execute(conn, """
            DELETE FROM dbo.Measurements WHERE id=2;
            ALTER TABLE dbo.Measurements ALTER COLUMN label NCHAR(4) NULL;
            ALTER TABLE dbo.Measurements ALTER COLUMN payload BINARY(4) NULL;
            ALTER TABLE dbo.Measurements ALTER COLUMN measured DATE NULL;
            """);
        await CaptureRows(true);
    }

    private static async Task AlterLegality(SqlConnection conn, List<string> events)
    {
        await Execute(conn, """
            CREATE TABLE dbo.TypeGate(id INT PRIMARY KEY, n INT NULL, rv ROWVERSION);
            CREATE TABLE dbo.GuidGate(id INT PRIMARY KEY, v NVARCHAR(40) NULL);
            """);
        foreach (var insert in new[] { "", "INSERT dbo.TypeGate(id,n) VALUES(1,NULL)", "INSERT dbo.TypeGate(id,n) VALUES(2,9)" })
        {
            if (insert.Length>0) await Execute(conn,insert);
            foreach (var spec in new[] { "n UNIQUEIDENTIFIER NULL", "n DATE NULL", "n ROWVERSION", "rv VARBINARY(8)" })
            {
                var error = await Assert.ThrowsAsync<SqlException>(() =>
                    Execute(conn,$"ALTER TABLE dbo.TypeGate ALTER COLUMN {spec}"));
                events.Add(JsonSerializer.Serialize(new { spec, errors = error.Errors.Cast<SqlError>()
                    .Select(e => new { e.Number, e.Class, e.State }) }));
            }
        }
        await using (var check = new SqlCommand("SELECT n,rv FROM dbo.TypeGate ORDER BY id",conn))
        await using (var reader = await check.ExecuteReaderAsync())
        {
            Assert.True(await reader.ReadAsync());
            Assert.True(reader.IsDBNull(0));
            var previous = (byte[])reader.GetValue(1);
            Assert.True(await reader.ReadAsync());
            Assert.Equal(9,reader.GetInt32(0));
            Assert.False(previous.SequenceEqual((byte[])reader.GetValue(1)));
            Assert.False(await reader.ReadAsync());
        }
        var guid = new Guid("00112233-4455-6677-8899-aabbccddeeff");
        await Execute(conn,$"INSERT dbo.GuidGate VALUES(1,'{guid:D}'),(2,'bad'),(3,NULL)");
        const string convert = "ALTER TABLE dbo.GuidGate ALTER COLUMN v UNIQUEIDENTIFIER NULL";
        var invalid = await Assert.ThrowsAsync<SqlException>(() => Execute(conn,convert));
        Assert.Equal(8169,invalid.Number);
        await Execute(conn,"DELETE FROM dbo.GuidGate WHERE id=2");
        await Execute(conn,convert);
        await using var query = new SqlCommand("SELECT v FROM dbo.GuidGate WHERE id=1",conn);
        Assert.Equal(guid,await query.ExecuteScalarAsync());
        await Execute(conn,"ALTER TABLE dbo.GuidGate ALTER COLUMN v VARCHAR(36) NULL");
        var actual = await query.ExecuteScalarAsync();
        events.Add(JsonSerializer.Serialize(new { guid,actual }));
        Assert.Equal(guid.ToString("D").ToUpperInvariant(),actual);
    }
}
