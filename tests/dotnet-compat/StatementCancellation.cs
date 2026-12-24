using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    /// A statement that is slow only because of its function still takes the attention of the client.
    [Theory]
    [InlineData("SELECT SUM(dbo.{0}(id)) FROM dbo.{1}")]
    [InlineData("SELECT dbo.{0}(id) FROM dbo.{1} WHERE dbo.{0}(id) < 0")]
    [InlineData("UPDATE dbo.{1} SET v = dbo.{0}(id)")]
    [InlineData("DELETE FROM dbo.{1} WHERE dbo.{0}(id) > 0")]
    public async Task StatementCancellation(string statement)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var db = new SqlConnection(connectionString);
            await db.OpenAsync();
            if (reference) await VerifyReference(db);
            var id = Guid.NewGuid().ToString("N");
            var (function, table) = ("slow_" + id, "rows_" + id);
            await Execute(db, $"CREATE TABLE dbo.{table}(id int PRIMARY KEY, v int)");
            try
            {
                await Execute(db, $"INSERT dbo.{table} SELECT TOP 20000 ROW_NUMBER() OVER(ORDER BY (SELECT 1)), 1 FROM sys.all_columns a CROSS JOIN sys.all_columns b");
                await Execute(db, $"CREATE FUNCTION dbo.{function}(@n int) RETURNS int AS BEGIN DECLARE @i int = 0; WHILE @i < 5000 SET @i += 1; RETURN @i END");
                await using var cmd = new SqlCommand(string.Format(statement, function, table), db) { CommandTimeout = 2 };
                try
                {
                    await cmd.ExecuteNonQueryAsync();
                    events.Add("completed");
                }
                catch (SqlException ex) { events.Add(ex.Number); }
                events.Add(db.State);
                await using var after = new SqlCommand($"SELECT CONCAT(COUNT(*), ':', SUM(v), ':', @@TRANCOUNT) FROM dbo.{table}", db);
                events.Add((await after.ExecuteScalarAsync())!);
            }
            finally
            {
                await using var cleanup = new SqlConnection(connectionString);
                await cleanup.OpenAsync();
                await Execute(cleanup, $"DROP TABLE dbo.{table}; DROP FUNCTION IF EXISTS dbo.{function}");
            }
            log.WriteLine($"{reference} {string.Join(" | ", events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt: false, pooling: false), false));
    }
}
