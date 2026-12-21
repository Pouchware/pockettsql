using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    public static TheoryData<bool, bool, bool, bool, bool> CancellationCases
    {
        get
        {
            var cases = new TheoryData<bool, bool, bool, bool, bool>();
            for (int mask = 0; mask < 32; mask++)
                cases.Add((mask & 1) != 0, (mask & 2) != 0, (mask & 4) != 0, (mask & 8) != 0, (mask & 16) != 0);
            return cases;
        }
    }

    [Theory]
    [MemberData(nameof(CancellationCases))]
    public async Task CancelBlockedWrite(bool schema, bool rpc, bool transaction, bool abort, bool caught)
        => await CheckCancellation(schema, rpc, transaction, abort, caught, false);

    [Theory]
    [MemberData(nameof(CancellationCases))]
    public async Task MarsCancelBlockedWriteMatrix(bool schema, bool rpc, bool transaction, bool abort, bool caught)
        => await CheckCancellation(schema, rpc, transaction, abort, caught, true);

    [Fact]
    public async Task MarsCancelBlockedWriteAfterCachePressure()
        => await CheckCancellation(true, false, true, true, false, true, true);

    [Fact]
    public async Task MarsCancelBlockedWriteAfterTempReads()
        => await CheckCancellation(true, false, true, true, false, true, true, true);

    private async Task CheckCancellation(bool schema, bool rpc, bool transaction, bool abort, bool caught, bool mars, bool pressure = false, bool readTemp = false)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"Wait{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            await using var owner = new SqlConnection(connectionString);
            await using var writer = new SqlConnection(new SqlConnectionStringBuilder(connectionString) { MultipleActiveResultSets = mars }.ConnectionString);
            await owner.OpenAsync();
            await writer.OpenAsync();
            if (reference) await VerifyReference(owner);
            var events = new List<object>();
            await Execute(owner, $"CREATE TABLE dbo.{name}(k int PRIMARY KEY,v int); INSERT dbo.{name} VALUES(1,10)");
            try
            {
                await Execute(writer, abort ? "SET XACT_ABORT ON" : "SET XACT_ABORT OFF");
                if (transaction && mars) await Execute(writer, "CREATE TABLE #prior(v int)");
                await using var tx = transaction && mars ? writer.BeginTransaction() : null;
                if (tx != null)
                {
                    await using var prior = new SqlCommand("INSERT #prior VALUES(7)", writer, tx);
                    events.Add(await prior.ExecuteNonQueryAsync());
                    if (pressure)
                    {
                        var source = readTemp ? "#prior" : "(VALUES (7)) AS data(v)";
                        var projections = Enumerable.Range(0, 96).Select(i => $"SELECT v AS c{i} FROM {source}");
                        await using var churn = new SqlCommand(string.Join(";", projections), writer, tx);
                        await using var reader = await churn.ExecuteReaderAsync();
                        do
                        {
                            Assert.True(await reader.ReadAsync());
                            events.Add(reader.GetInt32(0));
                        } while (await reader.NextResultAsync());
                    }
                }
                else if (transaction) await Execute(writer, "BEGIN TRANSACTION");
                else if (!rpc) await Execute(writer, "SET LOCK_TIMEOUT 5000");
                var update = $"UPDATE dbo.{name} SET v=v+{(rpc ? "@v" : "100")} WHERE k=1";
                if (caught)
                    update = $"BEGIN TRY {update}; END TRY BEGIN CATCH THROW 50001, 'Attention reached CATCH', 1; END CATCH";
                await using var cmd = new SqlCommand(update, writer, tx);
                if (rpc) cmd.Parameters.Add("@v", System.Data.SqlDbType.Int).Value = 100;
                // Leave more than one SMP window unread while cancelling a different SID.
                var siblingRows = string.Join(",", Enumerable.Range(1, 32).Select(n => $"({n})"));
                await using var sibling = new SqlCommand(
                    $"SELECT n, REPLICATE(N'x', 3900) FROM (VALUES {siblingRows}) AS v(n) ORDER BY n", writer, tx);
                await using var cursor = mars ? await sibling.ExecuteReaderAsync() : null;
                if (cursor != null) Assert.True(await cursor.ReadAsync());
                await Execute(owner, "BEGIN TRANSACTION");
                Task<int> work;
                try
                {
                    await Execute(owner, schema
                        ? $"ALTER TABLE dbo.{name} ADD extra int NULL"
                        : $"SELECT k FROM dbo.{name} WITH (HOLDLOCK)");
                    work = cmd.ExecuteNonQueryAsync();
                    await Task.Delay(150);
                    Assert.False(work.IsCompleted, "write did not wait for the held lock");
                    cmd.Cancel();
                    events.Add(await Task.WhenAny(work, Task.Delay(1500)) == work);
                }
                finally
                {
                    await Execute(owner, "ROLLBACK");
                }
                try { events.Add(await work); }
                catch (SqlException ex)
                {
                    foreach (SqlError e in ex.Errors)
                        events.Add((e.Number, e.Class, e.State, e.Message));
                }
                if (cursor != null)
                {
                    var padding = new string('x', 3900);
                    for (var n = 1; n <= 32; ++n)
                    {
                        if (n > 1) Assert.True(await cursor.ReadAsync());
                        Assert.Equal(n, cursor.GetInt32(0));
                        Assert.Equal(padding, cursor.GetString(1));
                    }
                    Assert.False(await cursor.ReadAsync());
                    await cursor.CloseAsync();
                }
                await using (var state = new SqlCommand($"SELECT @@TRANCOUNT, XACT_STATE(), v FROM dbo.{name} WHERE k=1", writer, tx?.Connection == null ? null : tx))
                await using (var result = await state.ExecuteReaderAsync())
                {
                    Assert.True(await result.ReadAsync());
                    events.Add((result.GetInt32(0), result.GetValue(1), result.GetInt32(2)));
                }
                // Committing a surviving transaction exposes a write that a
                // cleanup rollback could otherwise hide from the final check.
                if (tx != null)
                {
                    events.Add(tx.Connection != null);
                    if (tx.Connection != null) tx.Commit();
                    await using var persisted = new SqlCommand("SELECT COUNT(*) FROM #prior", writer);
                    events.Add((int)(await persisted.ExecuteScalarAsync())!);
                }
                else await Execute(writer, "IF @@TRANCOUNT > 0 COMMIT");
                events.Add(await Execute(writer, $"UPDATE dbo.{name} SET v=v+1 WHERE k=1"));
                await using var check = new SqlCommand($"SELECT v,@@TRANCOUNT,XACT_STATE() FROM dbo.{name} WHERE k=1", writer);
                await using var rows = await check.ExecuteReaderAsync();
                while (await rows.ReadAsync())
                    events.Add((rows.GetInt32(0), rows.GetInt32(1), rows.GetValue(2)));
                log.WriteLine(string.Join(Environment.NewLine, events));
                return events;
            }
            finally
            {
                await Execute(writer, "IF @@TRANCOUNT > 0 ROLLBACK");
                await Execute(owner, $"DROP TABLE dbo.{name}");
            }
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false,pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
