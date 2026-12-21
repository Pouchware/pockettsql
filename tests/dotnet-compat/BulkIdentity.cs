using System.Data;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task BulkIdentity(SqlConnection conn, List<string> events)
    {
        foreach (bool keep in new[] { false, true })
        {
            string table = keep ? "dbo.BulkPreserve" : "dbo.BulkGenerate";
            await Execute(conn, $"CREATE TABLE {table}(id INT IDENTITY(10,3) PRIMARY KEY, tag INT)");
            var data = new DataTable();
            data.Columns.Add("id", typeof(int));
            data.Columns.Add("tag", typeof(int));
            data.Rows.Add(71, 1);
            data.Rows.Add(68, 2);
            using var bulk = new SqlBulkCopy(conn, keep ? SqlBulkCopyOptions.KeepIdentity : SqlBulkCopyOptions.Default, null)
            {
                DestinationTableName = table
            };
            bulk.ColumnMappings.Add("id", "id");
            bulk.ColumnMappings.Add("tag", "tag");
            await bulk.WriteToServerAsync(data);
            await Execute(conn, $"INSERT {table}(tag) VALUES(3)");
            await using var cmd = new SqlCommand($"SELECT id,tag FROM {table} ORDER BY tag", conn);
            await using var reader = await cmd.ExecuteReaderAsync();
            int[] expected = keep ? [71,68,74] : [10,13,16];
            foreach (int id in expected)
            {
                Assert.True(await reader.ReadAsync());
                Assert.Equal(id, reader.GetInt32(0));
                events.Add(JsonSerializer.Serialize(new { keep, id=Cell(reader,0), tag=Cell(reader,1) }));
            }
            Assert.False(await reader.ReadAsync());
        }
    }
}
