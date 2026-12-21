using System.Data.Common;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task StatementCompletionCounts(bool rpc)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Counts{Guid.NewGuid():N}";
        async Task<List<int>> Run(string connectionString, bool reference)
        {
            var counts = new List<int>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            try
            {
                foreach (var sql in new[]
                {
                    $"CREATE TABLE {table}(id int PRIMARY KEY)",
                    $"CREATE INDEX idx ON {table}(id)",
                    $"ALTER TABLE {table} ADD v int DEFAULT 1",
                    $"UPDATE {table} SET v=1 WHERE id=1",
                    $"DELETE FROM {table} WHERE id=1",
                    $"INSERT {table}(id) VALUES(1),(2)",
                    $"UPDATE {table} SET v=3; ALTER TABLE {table} ADD w int NULL",
                    $"TRUNCATE TABLE {table}",
                    $"DROP TABLE {table}"
                })
                {
                    await using var cmd = new SqlCommand(sql, client);
                    if (rpc) cmd.Parameters.Add("@unused", System.Data.SqlDbType.Int).Value = 1;
                    counts.Add(await cmd.ExecuteNonQueryAsync());
                }
            }
            finally { await Execute(client, $"DROP TABLE IF EXISTS {table}"); }
            log.WriteLine($"{reference} {string.Join(", ", counts)}");
            return counts;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }

    [Theory]
    [InlineData(false, false)]
    [InlineData(false, true)]
    [InlineData(true, false)]
    [InlineData(true, true)]
    [InlineData(true, false, true)]
    [InlineData(true, true, true)]
    public async Task BackfillTransactions(bool self, bool rollback, bool implicitKey = false)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Related{Guid.NewGuid():N}";
        var child = self ? table : table + "Child";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            var key = implicitKey ? "" : "(x,y)";
            var fk = $"a int NULL,b int NULL, FOREIGN KEY(a,b) REFERENCES {table}{key}";
            var extra = self ? ", " + fk : "";
            await Execute(client, $"CREATE TABLE {table}(x int NOT NULL,y int NOT NULL, PRIMARY KEY(x,y){extra})");
            try
            {
                if (!self) await Execute(client, $"CREATE TABLE {child}({fk})");
                await Execute(client, $"INSERT {table}(x,y) VALUES(1,2)");
                await Execute(client, self
                    ? $"INSERT {table}(x,y,a,b) VALUES(3,4,1,2)"
                    : $"INSERT {child}(a,b) VALUES(1,2)");
                async Task Capture(string sql)
                {
                    await using var command = new SqlCommand(sql, client);
                    try
                    {
                        await using var reader = await command.ExecuteReaderAsync();
                        do
                        {
                            events.Add(reader.FieldCount);
                            foreach (var col in reader.GetColumnSchema())
                                events.Add((col.ColumnName, col.DataTypeName, col.ColumnSize,
                                    col.NumericPrecision, col.NumericScale, col.AllowDBNull));
                            while (await reader.ReadAsync())
                            {
                                events.Add("row");
                                for (var i=0; i<reader.FieldCount; i++) events.Add(reader.GetValue(i));
                            }
                        } while (await reader.NextResultAsync());
                        events.Add(("affected", reader.RecordsAffected));
                    }
                    catch (SqlException ex)
                    {
                        foreach (SqlError e in ex.Errors) events.Add((e.Number, e.Class, e.State));
                    }
                }
                await Execute(client, "BEGIN TRANSACTION");
                await Capture($"ALTER TABLE {table} ADD v int NOT NULL DEFAULT (2+3)");
                async Task Inspect()
                {
                    await Capture("SELECT @@TRANCOUNT, XACT_STATE()");
                    await Capture($"SELECT * FROM {table} ORDER BY x,y");
                    await Capture($"SELECT a,b FROM {child} WHERE a IS NOT NULL ORDER BY a,b");
                }
                await Inspect();
                await Capture(rollback ? "ROLLBACK TRANSACTION" : "COMMIT TRANSACTION");
                await Inspect();
                await Capture($"DELETE FROM {table} WHERE x=1 AND y=2");
                await Inspect();
            }
            finally
            {
                await Execute(client, "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION");
                if (!self) await Execute(client, $"DROP TABLE IF EXISTS {child}");
                await Execute(client, $"DROP TABLE {table}");
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
