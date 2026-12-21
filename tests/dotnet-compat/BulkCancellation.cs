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

    [Theory]
    [InlineData(false, false, false)]
    [InlineData(false, true, false)]
    [InlineData(true, false, false)]
    [InlineData(true, true, false)]
    [InlineData(false, false, true)]
    [InlineData(false, true, true)]
    [InlineData(true, false, true)]
    [InlineData(true, true, true)]
    [InlineData(true, false, true, true)]
    [InlineData(true, true, true, true)]
    public async Task AbortBulkCopyOnFailure(bool external, bool abort, bool duplicate, bool defaulted = false)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"BlockedCopy{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            await using var owner = new SqlConnection(connectionString);
            await using var writer = new SqlConnection(connectionString);
            await owner.OpenAsync();
            await writer.OpenAsync();
            if (reference) await VerifyReference(owner);
            var events = new List<object>();
            var definition = defaulted
                ? $"id int NOT NULL, tenant int NOT NULL DEFAULT 42, CONSTRAINT PK_{name} PRIMARY KEY (tenant,id)"
                : $"id int CONSTRAINT PK_{name} PRIMARY KEY";
            await Execute(owner, $"CREATE TABLE dbo.{name}({definition}); INSERT dbo.{name}(id) VALUES(1); CREATE TABLE dbo.{name}Marker(id int)");
            try
            {
                await Execute(writer, abort ? "SET XACT_ABORT ON" : "SET XACT_ABORT OFF");
                using var tx = external ? writer.BeginTransaction() : null;
                await using var marker = new SqlCommand($"INSERT dbo.{name}Marker VALUES(9)", writer, tx);
                await marker.ExecuteNonQueryAsync();
                using var bulk = new SqlBulkCopy(writer, SqlBulkCopyOptions.Default, tx)
                {
                    DestinationTableName = $"dbo.{name}", NotifyAfter = 1, BulkCopyTimeout = 2
                };
                var data = new DataTable();
                data.Columns.Add("id", typeof(int));
                data.Rows.Add(2);
                if (defaulted) bulk.ColumnMappings.Add("id", "id");
                if (duplicate) data.Rows.Add(1);
                int copied = 0;
                bulk.SqlRowsCopied += (_, args) => copied++;
                if (!duplicate) await Execute(owner, $"BEGIN TRAN; SELECT id FROM dbo.{name} WITH (HOLDLOCK)");
                try
                {
                    var work = bulk.WriteToServerAsync(data);
                    events.Add(await Task.WhenAny(work, Task.Delay(5000)) == work);
                    if (!work.IsCompleted) await Execute(owner, "ROLLBACK");
                    try { await work; events.Add("completed"); }
                    catch (SqlException ex)
                    {
                        foreach (SqlError err in ex.Errors)
                            events.Add((err.Number, err.Class, err.State, err.Message));
                    }
                    events.Add(copied);
                }
                finally
                {
                    await Execute(owner, "IF @@TRANCOUNT > 0 ROLLBACK");
                }
                events.Add(tx?.Connection != null);
                await using (var state = new SqlCommand("SELECT @@TRANCOUNT, XACT_STATE()", writer, tx?.Connection == null ? null : tx))
                await using (var result = await state.ExecuteReaderAsync())
                {
                    Assert.True(await result.ReadAsync());
                    events.Add((result.GetInt32(0), result.GetValue(1)));
                }
                if (tx?.Connection != null) tx.Commit();
                await using var count = new SqlCommand($"SELECT COUNT(*) FROM dbo.{name}Marker", owner);
                events.Add((int)(await count.ExecuteScalarAsync())!);
                await using var cmd = new SqlCommand($"SELECT id FROM dbo.{name} ORDER BY id", owner);
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync()) events.Add(("id", rows.GetInt32(0)));
                events.Add(writer.State);
                log.WriteLine(string.Join(Environment.NewLine, events));
                return events;
            }
            finally
            {
                await writer.CloseAsync();
                await Execute(owner, $"DROP TABLE dbo.{name}; DROP TABLE dbo.{name}Marker");
            }
        }
        var expected = await Run(cs, true);
        Assert.DoesNotContain("completed", expected);
        Assert.Equal(expected, await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
