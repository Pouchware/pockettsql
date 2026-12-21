using System.Data.Common;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    // The Rust streaming sink pauses on its first row. On the reference
    // server, use backpressure to leave a statement executing at the same point.
    [Fact]
    public async Task InFlightSchemaReference()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        await using var source = new SqlConnection(cs);
        await using var ddl = new SqlConnection(cs);
        await source.OpenAsync();
        await ddl.OpenAsync();
        await VerifyReference(source);
        var name = $"Stream{Guid.NewGuid():N}";
        await Execute(ddl, $"SET LOCK_TIMEOUT 0; CREATE TABLE dbo.{name}(k int); INSERT dbo.{name} VALUES(1),(2)");
        try
        {
            var alter = $"ALTER TABLE dbo.{name} ADD extra int NULL";
            var joins = string.Concat(Enumerable.Range(1, 14).Select(i => $" CROSS JOIN dbo.{name} t{i}"));
            await using (var cmd = new SqlCommand($"SELECT t0.k, REPLICATE('x',4000) FROM dbo.{name} t0{joins}", source))
            await using (var rows = await cmd.ExecuteReaderAsync(System.Data.CommandBehavior.SequentialAccess))
            {
                try
                {
                    Assert.True(await rows.ReadAsync());
                    var ex = await Assert.ThrowsAsync<SqlException>(() => Execute(ddl, alter));
                    Assert.Equal((1222, 16, 56), (ex.Number, (int)ex.Class, (int)ex.State));
                }
                finally { cmd.Cancel(); }
            }
            await Execute(ddl, alter);
        }
        finally
        {
            await Execute(ddl, $"SET LOCK_TIMEOUT -1; DROP TABLE dbo.{name}");
        }
    }

    [Theory]
    [InlineData(0, false)]
    [InlineData(100, false)]
    [InlineData(0, true)]
    [InlineData(100, true)]
    public async Task CachedInsertAcrossIndexChanges(int timeout, bool filtered)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        string name = $"Changing{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            await using var writer = new SqlConnection(connectionString);
            await using var ddl = new SqlConnection(connectionString);
            await writer.OpenAsync();
            await ddl.OpenAsync();
            if (reference) await VerifyReference(writer);
            var events = new List<object>();
            await Execute(ddl, $"CREATE TABLE dbo.{name}(k int NOT NULL, d int NOT NULL DEFAULT 17)");
            try
            {
                await using var cmd = new SqlCommand($"INSERT dbo.{name}(k) VALUES(@v)", writer);
                var param = cmd.Parameters.Add("@v", System.Data.SqlDbType.Int);
                async Task Write(int value)
                {
                    param.Value = value;
                    try
                    {
                        events.Add(("affected", await cmd.ExecuteNonQueryAsync()));
                    }
                    catch (SqlException ex)
                    {
                        foreach (SqlError error in ex.Errors)
                            events.Add((error.Number, error.Class, error.State, error.Message));
                    }
                }
                await using var select = new SqlCommand($"SELECT * FROM dbo.{name} WHERE k=@key ORDER BY d", writer);
                select.Parameters.Add("@key", System.Data.SqlDbType.Int).Value = 1;
                async Task Read()
                {
                    await using var r = await select.ExecuteReaderAsync();
                    foreach (var c in r.GetColumnSchema())
                        events.Add((c.ColumnName, c.DataTypeName, c.ColumnSize, c.AllowDBNull,
                            c.NumericPrecision, c.NumericScale));
                    while (await r.ReadAsync())
                        for (int i = 0; i < r.FieldCount; i++)
                            events.Add(r.GetValue(i));
                }
                await Write(1);
                await Write(2);
                await Read();
                await Read();
                await Execute(ddl, $"ALTER TABLE dbo.{name} ADD amount bigint NULL");
                await Execute(ddl, $"UPDATE dbo.{name} SET amount=4294967297 WHERE k=1");
                await Read();
                await Execute(ddl, $"ALTER TABLE dbo.{name} DROP COLUMN amount");
                await Read();
                await Execute(ddl, $"CREATE UNIQUE INDEX IX_{name} ON dbo.{name}(d,k)");
                await Write(2);
                await Write(3);
                await Execute(writer, "CREATE TABLE #sink(k INT)");
                await Execute(writer, $"SET LOCK_TIMEOUT {timeout}");
                await Execute(ddl, "BEGIN TRANSACTION");
                try
                {
                    await Execute(ddl, $"DROP INDEX IX_{name} ON dbo.{name}");
                    await Write(5);
                    foreach (var sql in new[] {
                        $"SELECT * FROM dbo.{name}",
                        $"SELECT * FROM dbo.{name} WITH (NOLOCK)",
                        $"WITH C AS (SELECT k FROM dbo.{name}) SELECT k FROM C",
                        $"SELECT k FROM (SELECT k FROM dbo.{name}) AS derived",
                        $"SELECT 0 UNION ALL SELECT k FROM dbo.{name}",
                        $"SELECT (SELECT MAX(k) FROM dbo.{name})",
                        $"SELECT 1 WHERE EXISTS (SELECT 1 FROM dbo.{name})",
                        $"SELECT CASE WHEN 1 IN (SELECT k FROM dbo.{name}) THEN 1 END",
                        $"INSERT #sink SELECT k FROM dbo.{name}",
                        $"UPDATE #sink SET k=(SELECT MAX(k) FROM dbo.{name})",
                        $"DELETE FROM #sink WHERE EXISTS (SELECT 1 FROM dbo.{name})",
                        $"UPDATE dbo.{name} SET d=9 WHERE k=1",
                        $"DELETE FROM dbo.{name} WHERE k=2"
                    })
                    {
                        try { events.Add(("affected", await Execute(writer, sql))); }
                        catch (SqlException ex)
                        {
                            foreach (SqlError error in ex.Errors)
                                events.Add((error.Number, error.Class, error.State, error.Message));
                        }
                    }
                }
                finally
                {
                    await Execute(ddl, "ROLLBACK");
                    await Execute(writer, "SET LOCK_TIMEOUT -1");
                }
                await Write(5);
                await Execute(writer, "BEGIN TRANSACTION; SAVE TRANSACTION BeforeDrop");
                try
                {
                    await Execute(writer, $"DROP INDEX IX_{name} ON dbo.{name}");
                    await Write(2);
                    await Execute(writer, $"ALTER TABLE dbo.{name} ADD temporary_value int NULL");
                    await Read();
                    await Execute(writer, "ROLLBACK TRANSACTION BeforeDrop");
                    await Write(2);
                    await Read();
                    await Write(4);
                    await Execute(writer, "COMMIT");
                }
                finally
                {
                    await Execute(writer, "IF @@TRANCOUNT > 0 ROLLBACK");
                }
                await Execute(ddl, $"SET LOCK_TIMEOUT {timeout}");
                await Execute(writer, "BEGIN TRANSACTION");
                try
                {
                    var predicate = filtered ? " WHERE k=1" : "";
                    await Execute(writer, $"SELECT k FROM dbo.{name} WITH (HOLDLOCK){predicate}");
                    foreach (var sql in new[] {
                        $"ALTER TABLE dbo.{name} ADD blocked int NULL",
                        $"DROP INDEX IX_{name} ON dbo.{name}"
                    })
                    {
                        try { events.Add(("affected", await Execute(ddl, sql))); }
                        catch (SqlException ex)
                        {
                            foreach (SqlError error in ex.Errors)
                                events.Add((error.Number, error.Class, error.State, error.Message));
                        }
                    }
                }
                finally
                {
                    await Execute(writer, "ROLLBACK");
                    await Execute(ddl, "SET LOCK_TIMEOUT -1");
                }
                await Execute(ddl, $"DROP INDEX IX_{name} ON dbo.{name}");
                await Write(2);
                await using var query = new SqlCommand($"SELECT k,d FROM dbo.{name} ORDER BY k,d", ddl);
                await using var rows = await query.ExecuteReaderAsync();
                while (await rows.ReadAsync())
                    events.Add((rows.GetInt32(0), rows.GetInt32(1)));
                return events;
            }
            finally
            {
                await Execute(ddl, $"DROP TABLE dbo.{name}");
            }
        }
        var expected = await Run(cs, true);
        log.WriteLine(string.Join(Environment.NewLine, expected));
        var actual = await Run(fx.ConnectionString(encrypt:false, pooling:false), false);
        log.WriteLine(string.Join(Environment.NewLine, actual));
        Assert.Equal(expected, actual);
    }
}
