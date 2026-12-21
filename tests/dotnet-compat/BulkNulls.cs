using System.Data;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    public static IEnumerable<object[]> BulkNullCases()
    {
        foreach (var keep in new[] { false, true })
        foreach (var omit in new[] { false, true })
        foreach (var required in new[] { false, true })
        foreach (var batch in new[] { 0, 1 })
            yield return new object[] { keep, omit, required, batch };
    }

    [Theory]
    [MemberData(nameof(BulkNullCases))]
    public async Task BulkNulls(bool keep, bool omit, bool required, int batch)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.BulkNulls{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            var nullable = required ? "NOT NULL" : "NULL";
            await Execute(client, $"CREATE TABLE {table}(id int PRIMARY KEY, qty int {nullable} DEFAULT (7+2), label nvarchar(20) NULL DEFAULT N'fallback')");
            try
            {
                using var data = new DataTable();
                data.Columns.Add("id", typeof(int));
                data.Columns.Add("qty", typeof(int));
                data.Columns.Add("label", typeof(string));
                data.Rows.Add(1, 0, "");
                data.Rows.Add(2, DBNull.Value, DBNull.Value);
                data.Rows.Add(3, 12, DBNull.Value);
                data.Rows.Add(4, DBNull.Value, "ok");
                var options = keep ? SqlBulkCopyOptions.KeepNulls : SqlBulkCopyOptions.Default;
                using var copy = new SqlBulkCopy(client, options, null)
                    { DestinationTableName = table, BatchSize = batch };
                copy.ColumnMappings.Add("id","id");
                if (!omit) copy.ColumnMappings.Add("qty","qty");
                copy.ColumnMappings.Add("label","label");
                try { await copy.WriteToServerAsync(data); }
                catch (SqlException failure)
                {
                    foreach (SqlError error in failure.Errors)
                        events.Add((error.Number, error.Class, error.State));
                }
                catch (InvalidOperationException ex) { events.Add((ex.GetType(),ex.InnerException?.GetType())); }
                await using var cmd = new SqlCommand($"SELECT id,qty,label FROM {table} ORDER BY id", client);
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync()) events.Add((rows.GetValue(0),rows.GetValue(1),rows.GetValue(2)));
            }
            finally { await Execute(client, $"DROP TABLE {table}"); }
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
