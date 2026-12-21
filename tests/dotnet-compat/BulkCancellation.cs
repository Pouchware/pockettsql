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
    [InlineData(false, false, true, false, 1)]
    [InlineData(true, false, true, false, 1)]
    [InlineData(true, true, true, false, 1)]
    [InlineData(false, false, true, false, 7)]
    [InlineData(true, false, true, false, 7)]
    [InlineData(true, true, true, false, 7)]
    [InlineData(false, false, true, false, 1, 0)]
    [InlineData(false, false, true, false, 1, 4)]
    [InlineData(false, false, true, false, 7, 4)]
    [InlineData(false, false, true, false, 1, 4, 99)]
    [InlineData(false, false, true, false, 1, 4, 12)]
    [InlineData(false, false, true, false, 1, 4, 10)]
    public async Task AbortBulkCopyOnFailure(bool external, bool abort, bool duplicate, bool defaulted = false, int increment = 0, int prefix = 1, int collision = 1)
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
            if (increment != 0) definition += $", seq int IDENTITY(1,{increment})";
            await Execute(owner, $"CREATE TABLE dbo.{name}({definition}); INSERT dbo.{name}(id) VALUES({collision}); CREATE TABLE dbo.{name}Marker(id int)");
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
                for (int i = 0; i < prefix; i++) data.Rows.Add(10 + i);
                if (defaulted || increment != 0) bulk.ColumnMappings.Add("id", "id");
                if (duplicate) data.Rows.Add(collision);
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
                if (increment != 0)
                {
                    await Execute(owner, $"INSERT dbo.{name}(id) VALUES(3)");
                    await using var next = new SqlCommand($"SELECT seq FROM dbo.{name} WHERE id=3", owner);
                    events.Add(("next identity", (int)(await next.ExecuteScalarAsync())!));
                }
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

    [Theory]
    [InlineData("")]
    [InlineData("PRIMARY KEY")]
    [InlineData("PRIMARY KEY NONCLUSTERED")]
    [InlineData("UNIQUE")]
    [InlineData("", "CREATE INDEX ix ON")]
    [InlineData("", "CREATE UNIQUE INDEX ix ON")]
    [InlineData("", "CREATE UNIQUE INDEX ix ON", "DESC")]
    [InlineData("UNIQUE", "", "ASC", true)]
    [InlineData("", "CREATE UNIQUE INDEX ix ON", "DESC", true)]
    [InlineData("PRIMARY KEY", "", "ASC", false, "UNIQUE")]
    [InlineData("UNIQUE", "", "ASC", false, "UNIQUE")]
    [InlineData("UNIQUE", "", "ASC", false, "PRIMARY KEY NONCLUSTERED")]
    [InlineData("", "CREATE UNIQUE INDEX ix ON", "DESC", false, "UNIQUE")]
    public async Task BulkIdentityAssignment(string key, string index = "", string direction = "ASC", bool identityPrimary = false, string identityIndex = "")
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"OrderCopy{Guid.NewGuid():N}";
        async Task<List<(int, int)>> Run(string connectionString, bool reference)
        {
            await using var conn = new SqlConnection(connectionString);
            await conn.OpenAsync();
            if (reference) await VerifyReference(conn);
            var identityKey = identityPrimary ? "PRIMARY KEY" : identityIndex;
            await Execute(conn, $"CREATE TABLE dbo.{name}(id int NOT NULL {key}, seq int IDENTITY(1,1) {identityKey})");
            try
            {
                if (index.Length > 0) await Execute(conn, $"{index} dbo.{name}(id {direction})");
                using var bulk = new SqlBulkCopy(conn) { DestinationTableName = $"dbo.{name}" };
                bulk.ColumnMappings.Add("id", "id");
                var data = new DataTable();
                data.Columns.Add("id", typeof(int));
                foreach (int id in new[] { 42, -1, 3, 2 }) data.Rows.Add(id);
                await bulk.WriteToServerAsync(data);
                await using var cmd = new SqlCommand($"SELECT id, seq FROM dbo.{name} ORDER BY seq", conn);
                await using var rows = await cmd.ExecuteReaderAsync();
                var result = new List<(int, int)>();
                while (await rows.ReadAsync()) result.Add((rows.GetInt32(0), rows.GetInt32(1)));
                Assert.Equal(4, result.Count);
                return result;
            }
            finally { await Execute(conn, $"DROP TABLE dbo.{name}"); }
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }

    [Theory]
    [InlineData(0)]
    [InlineData(3)]
    [InlineData(0, "PRIMARY KEY")]
    [InlineData(0, "PRIMARY KEY NONCLUSTERED")]
    [InlineData(0, "UNIQUE")]
    public async Task BulkIdentityAssignmentComposite(int batchSize, string secondary = "")
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"CompositeCopy{Guid.NewGuid():N}";
        async Task<List<(string, long, int)>> Run(string connectionString, bool reference)
        {
            await using var conn = new SqlConnection(connectionString);
            await conn.OpenAsync();
            if (reference) await VerifyReference(conn);
            await Execute(conn, $"CREATE TABLE dbo.{name}(seq int IDENTITY(100,-3), id bigint NOT NULL {secondary}, label nvarchar(20) NOT NULL)");
            try
            {
                await Execute(conn, $"CREATE UNIQUE INDEX ix ON dbo.{name}(label ASC, id DESC)");
                using var bulk = new SqlBulkCopy(conn) { DestinationTableName = $"dbo.{name}", BatchSize = batchSize };
                bulk.ColumnMappings.Add("label", "label");
                bulk.ColumnMappings.Add("id", "id");
                var data = new DataTable();
                data.Columns.Add("label", typeof(string));
                data.Columns.Add("id", typeof(long));
                data.Rows.Add("z", 1L);
                data.Rows.Add("a", 9007199254740992L);
                data.Rows.Add("A", 9007199254740993L);
                data.Rows.Add("k", 2L);
                data.Rows.Add("B", -3L);
                await bulk.WriteToServerAsync(data);
                await using var cmd = new SqlCommand($"SELECT label,id,seq FROM dbo.{name} ORDER BY seq DESC", conn);
                await using var rows = await cmd.ExecuteReaderAsync();
                var result = new List<(string, long, int)>();
                while (await rows.ReadAsync()) result.Add((rows.GetString(0), rows.GetInt64(1), rows.GetInt32(2)));
                Assert.Equal(data.Rows.Count, result.Count);
                log.WriteLine(string.Join(", ", result));
                return result;
            }
            finally { await Execute(conn, $"DROP TABLE dbo.{name}"); }
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
