using System.Data;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false, "bad", 0)]
    [InlineData(false, "-2", 0)]
    [InlineData(true, "bad", 0)]
    [InlineData(true, "-2", 0)]
    [InlineData(true, "bad", 1)]
    [InlineData(true, "-2", 1)]
    [InlineData(true, "2", 0)]
    [InlineData(false, "2", 0)]
    [InlineData(false, "-2", 0, true)]
    [InlineData(true, "-2", 0, true)]
    [InlineData(true, "-2", 1, true)]
    [InlineData(true, "2", 0, true)]
    [InlineData(false, "-2", 0, true, true)]
    [InlineData(false, "-2", 0, false, true)]
    [InlineData(false, "-2", 0, true, true, true)]
    [InlineData(false, "-2", 0, false, true, true)]
    [InlineData(false, "1", 0, true)]
    [InlineData(false, "1", 0, false)]
    public async Task BulkCheckState(bool check, string value, int batchSize, bool foreign = false, bool rollback = false, bool save = false)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.BulkCheck{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            if (foreign)
                await Execute(client, $"CREATE TABLE {table}Parent(v nvarchar(20) PRIMARY KEY); INSERT {table}Parent VALUES('1'),('2'),('3')");
            var constraint = foreign ? $"REFERENCES {table}Parent(v)" : "CHECK (CAST(v AS int)>0)";
            var view = foreign ? "foreign_keys" : "check_constraints";
            await Execute(client, $"CREATE TABLE {table}(v nvarchar(20) NOT NULL {constraint}, UNIQUE(v))");
            try
            {
                var options = check ? SqlBulkCopyOptions.CheckConstraints : SqlBulkCopyOptions.Default;
                using var tx = rollback ? client.BeginTransaction() : null;
                if (save) tx!.Save("checkpoint1");
                using var copy = new SqlBulkCopy(client, options, tx)
                    { DestinationTableName = table, BatchSize = batchSize };
                using var data = new DataTable();
                data.Columns.Add("v", typeof(string));
                foreach (var item in new[] { "1", value, "3" }) data.Rows.Add(item);
                try { await copy.WriteToServerAsync(data); }
                catch (SqlException failure)
                {
                    foreach (SqlError error in failure.Errors)
                        events.Add((error.Number, error.Class, error.State));
                }
                async Task Observe(SqlTransaction? transaction)
                {
                    await using var cmd = new SqlCommand(
                        $"SELECT @@ERROR, @@ROWCOUNT, @@TRANCOUNT, XACT_STATE(); SELECT v FROM {table} ORDER BY v; SELECT is_disabled,is_not_trusted FROM sys.{view} WHERE parent_object_id=OBJECT_ID('{table}')", client, transaction);
                    await using var rows = await cmd.ExecuteReaderAsync();
                    Assert.True(await rows.ReadAsync());
                    events.Add((rows.GetValue(0), rows.GetValue(1), rows.GetValue(2), rows.GetValue(3)));
                    Assert.True(await rows.NextResultAsync());
                    while (await rows.ReadAsync()) events.Add(rows.GetString(0));
                    Assert.True(await rows.NextResultAsync());
                    Assert.True(await rows.ReadAsync());
                    events.Add((rows.GetValue(0), rows.GetValue(1)));
                }
                await Observe(tx);
                if (tx != null)
                {
                    if (save)
                    {
                        tx.Rollback("checkpoint1");
                        await Observe(tx);
                    }
                    tx.Rollback();
                    await Observe(null);
                }
                var invalid = await Assert.ThrowsAsync<SqlException>(async () =>
                    { await Execute(client, $"INSERT {table} VALUES('-9')"); });
                foreach (SqlError error in invalid.Errors)
                    events.Add((error.Number, error.Class, error.State));
            }
            finally
            {
                await Execute(client, $"DROP TABLE {table}");
                if (foreign) await Execute(client, $"DROP TABLE {table}Parent");
            }
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
