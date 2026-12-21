using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(true, true, true)]
    [InlineData(true, false, true)]
    [InlineData(false, true, true)]
    [InlineData(false, false, true)]
    [InlineData(true, true, false)]
    [InlineData(true, false, false)]
    [InlineData(false, true, false)]
    [InlineData(false, false, false)]
    public Task MarsTransactionBoundary(bool commit, bool sql, bool large)
        => RunBoundary(commit, sql, large, Operation.Normal);

    public enum Operation { Normal, Rpc, Nested, Save, Closed, Dynamic, RollbackMark, SaveSql, NestedSmall, NestedClosed, NestedDrain, Begin }

    [Theory]
    [InlineData(Operation.NestedSmall)]
    [InlineData(Operation.NestedClosed)]
    [InlineData(Operation.NestedDrain)]
    [InlineData(Operation.RollbackMark)]
    [InlineData(Operation.SaveSql)]
    [InlineData(Operation.Begin)]
    [InlineData(Operation.Rpc)]
    [InlineData(Operation.Nested)]
    [InlineData(Operation.Save)]
    [InlineData(Operation.Closed)]
    [InlineData(Operation.Dynamic)]
    public Task MarsTransactionBoundaryOther(Operation operation)
        => RunBoundary(true, true, operation != Operation.NestedSmall, operation);

    private async Task RunBoundary(bool commit, bool sql, bool large, Operation operation)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"Boundary{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var owner = new SqlConnection(connectionString);
            await using var client = new SqlConnection(new SqlConnectionStringBuilder(connectionString)
                { MultipleActiveResultSets = true, Pooling = false, PacketSize = 4096 }.ConnectionString);
            await owner.OpenAsync();
            await client.OpenAsync();
            if (reference) await VerifyReference(owner);
            await Execute(owner, $"CREATE TABLE dbo.{name}(v int)");
            try
            {
                using var tx = client.BeginTransaction();
                await using var write = new SqlCommand($"INSERT dbo.{name} VALUES(7)", client, tx);
                events.Add(await write.ExecuteNonQueryAsync());
                if (operation == Operation.RollbackMark) tx.Save("mark");
                if (operation is Operation.Nested or Operation.NestedSmall or Operation.NestedClosed or Operation.NestedDrain)
                {
                    await using var begin = new SqlCommand("BEGIN TRANSACTION", client, tx);
                    events.Add(await begin.ExecuteNonQueryAsync());
                }
                var values = string.Join(",", Enumerable.Range(1, large ? 128 : 1).Select(n => $"({n})"));
                await using var read = new SqlCommand(
                    $"SELECT n,REPLICATE(N'x',{(large ? 3900 : 1)}) FROM (VALUES {values}) AS t(n) ORDER BY n", client, tx);
                await using var cursor = await read.ExecuteReaderAsync();
                Assert.True(await cursor.ReadAsync());
                events.Add(cursor.GetInt32(0));
                if (operation is Operation.Closed or Operation.NestedClosed) await cursor.CloseAsync();
                try
                {
                    if (operation == Operation.Save) tx.Save("mark");
                    else if (operation == Operation.RollbackMark) tx.Rollback("mark");
                    else if (sql)
                    {
                        var batch = operation switch
                        {
                            Operation.SaveSql => "SAVE TRANSACTION mark",
                            Operation.Begin => "BEGIN TRANSACTION",
                            Operation.Rpc => "IF @doit=1 COMMIT",
                            Operation.Dynamic => "EXEC(N'COMMIT')",
                            _ => commit ? "COMMIT" : "ROLLBACK"
                        };
                        await using var end = new SqlCommand(batch, client, tx);
                        if (operation == Operation.Rpc) end.Parameters.Add("@doit", System.Data.SqlDbType.Int).Value = 1;
                        events.Add(await end.ExecuteNonQueryAsync());
                    }
                    else if (commit) tx.Commit();
                    else tx.Rollback();
                    events.Add("completed");
                }
                catch (SqlException ex)
                {
                    foreach (SqlError e in ex.Errors)
                        events.Add((e.Number, e.Class, e.State, e.Message));
                }
                events.Add(tx.Connection != null);
                if (tx.Connection != null && !cursor.IsClosed)
                {
                    await using var during = new SqlCommand("SELECT @@TRANCOUNT, XACT_STATE()", client, tx);
                    await using var state = await during.ExecuteReaderAsync();
                    Assert.True(await state.ReadAsync());
                    events.Add((state.GetInt32(0), state.GetValue(1)));
                }
                if (operation == Operation.NestedDrain)
                    while (await cursor.ReadAsync()) { }
                await cursor.CloseAsync();
                if (tx.Connection != null)
                {
                    await using var state = new SqlCommand("SELECT @@TRANCOUNT, XACT_STATE()", client, tx);
                    await using (var row = await state.ExecuteReaderAsync())
                    {
                        Assert.True(await row.ReadAsync());
                        events.Add((row.GetInt32(0), row.GetValue(1)));
                    }
                    tx.Rollback();
                }
                await using var verify = new SqlCommand($"SELECT COUNT(*) FROM dbo.{name}", owner);
                events.Add((int)(await verify.ExecuteScalarAsync())!);
                log.WriteLine(string.Join(Environment.NewLine, events));
                return events;
            }
            finally
            {
                await client.CloseAsync();
                await Execute(owner, $"DROP TABLE dbo.{name}");
            }
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false,pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
