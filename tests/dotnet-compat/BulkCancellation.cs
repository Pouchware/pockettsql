using System.Data;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(0, false, false)]
    [InlineData(2, false, false)]
    [InlineData(2, true, false)]
    [InlineData(2, false, true)]
    public async Task AbortBulkCopy(int batchSize, bool external, bool separate)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"Copy{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            await using var conn = new SqlConnection(connectionString);
            await conn.OpenAsync();
            if (reference) await VerifyReference(conn);
            var events = new List<object>();
            await Execute(conn, $"CREATE TABLE dbo.{name}(id int PRIMARY KEY, v nvarchar(4000))");
            try
            {
                using var tx = external ? conn.BeginTransaction() : null;
                using var bulk = new SqlBulkCopy(conn, separate ? SqlBulkCopyOptions.UseInternalTransaction : SqlBulkCopyOptions.Default, tx)
                {
                    DestinationTableName = $"dbo.{name}", BatchSize = batchSize, NotifyAfter = 1,
                    BulkCopyTimeout = 8
                };
                var data = new DataTable();
                data.Columns.Add("id", typeof(int));
                data.Columns.Add("v", typeof(string));
                for (int i = 1; i <= 6; i++) data.Rows.Add(i, new string((char)('a' + i), 4000));
                bulk.SqlRowsCopied += (_, args) =>
                {
                    events.Add(args.RowsCopied);
                    args.Abort = args.RowsCopied == 3;
                };
                var ex = await Assert.ThrowsAsync<Microsoft.Data.OperationAbortedException>(() => bulk.WriteToServerAsync(data));
                events.Add(ex.Message);
                async Task Observe(SqlTransaction? active)
                {
                    await using var cmd = new SqlCommand($"SELECT @@TRANCOUNT,XACT_STATE(),COUNT(*) FROM dbo.{name}", conn, active);
                    await using var rows = await cmd.ExecuteReaderAsync();
                    Assert.True(await rows.ReadAsync());
                    events.Add((rows.GetInt32(0), rows.GetValue(1), rows.GetInt32(2)));
                }
                await Observe(tx?.Connection == null ? null : tx);
                if (tx?.Connection != null) tx.Commit();
                await Observe(null);
                await using var check = new SqlCommand($"SELECT id,v FROM dbo.{name} ORDER BY id", conn);
                await using var reader = await check.ExecuteReaderAsync();
                while (await reader.ReadAsync())
                {
                    var id = reader.GetInt32(0);
                    Assert.Equal(data.Rows[id - 1][1], reader.GetString(1));
                    events.Add(("id", id));
                }
                log.WriteLine(string.Join(Environment.NewLine, events));
                return events;
            }
            finally
            {
                await using var cleanup = new SqlConnection(connectionString);
                await cleanup.OpenAsync();
                await Execute(cleanup, $"DROP TABLE dbo.{name}");
            }
        }
        var expected = await Run(cs, true);
        Assert.Contains(3L, expected);
        Assert.Equal(expected, await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
