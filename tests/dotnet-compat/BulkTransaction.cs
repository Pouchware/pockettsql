using System.Data;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task BulkTransaction(SqlConnection conn, List<string> events)
    {
        await Execute(conn, "CREATE TABLE dbo.BulkTxProbe(id INT PRIMARY KEY, label NVARCHAR(4) NOT NULL)");
        foreach (var mode in new[] { "rollback", "duplicate", "commit" })
        {
            using var transaction = conn.BeginTransaction();
            using var bulk = new SqlBulkCopy(conn, SqlBulkCopyOptions.Default, transaction)
            {
                DestinationTableName = "dbo.BulkTxProbe",
                BatchSize = 2
            };
            var data = new DataTable();
            data.Columns.Add("id", typeof(int));
            data.Columns.Add("label", typeof(string));
            data.Rows.Add(1, "😀");
            data.Rows.Add(mode == "duplicate" ? 1 : 2, "two");
            if (mode == "duplicate")
            {
                var error = await Assert.ThrowsAsync<SqlException>(() => bulk.WriteToServerAsync(data));
                events.Add(JsonSerializer.Serialize(new { mode, error.Number, error.Class, error.State }));
            }
            else await bulk.WriteToServerAsync(data);

            if (transaction.Connection is not null)
            {
                await using var state = new SqlCommand("SELECT @@TRANCOUNT, XACT_STATE(), COUNT(*) FROM dbo.BulkTxProbe", conn, transaction);
                await using (var reader = await state.ExecuteReaderAsync())
                {
                    Assert.True(await reader.ReadAsync());
                    Assert.Equal(mode == "duplicate" ? 0 : 2, reader.GetInt32(2));
                    events.Add(JsonSerializer.Serialize(new { mode, depth=Cell(reader,0), state=Cell(reader,1), count=Cell(reader,2) }));
                }
                if (mode == "commit") transaction.Commit();
                else transaction.Rollback();
            }
            await using var check = new SqlCommand("SELECT id,label FROM dbo.BulkTxProbe ORDER BY id", conn);
            await using var rows = await check.ExecuteReaderAsync();
            int count = 0;
            while (await rows.ReadAsync())
            {
                Assert.Equal(++count, rows.GetInt32(0));
                Assert.Equal(count == 1 ? "😀" : "two", rows.GetString(1));
                events.Add(JsonSerializer.Serialize(new {mode,id=Cell(rows,0),label=Cell(rows,1)}));
            }
            Assert.Equal(mode == "commit" ? 2 : 0, count);
        }
    }
}
