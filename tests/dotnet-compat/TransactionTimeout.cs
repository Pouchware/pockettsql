using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    public static IEnumerable<object[]> TimeoutCases()
    {
        foreach (var operation in new[] { "update", "delete", "read", "schema", "schema_read" })
        foreach (var abort in new[] { false, true })
        foreach (var caught in new[] { false, true })
            yield return new object[] { operation, abort, caught };
    }

    [Theory]
    [MemberData(nameof(TimeoutCases))]
    public async Task TransactionTimeout(string operation, bool abort, bool caught)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var owner = new SqlConnection(connectionString);
            await using var waiter = new SqlConnection(connectionString);
            await owner.OpenAsync();
            await waiter.OpenAsync();
            if (reference) await VerifyReference(owner);
            var table = "dbo.timeout_" + Guid.NewGuid().ToString("N");
            await Execute(owner, $"CREATE TABLE {table}(id int PRIMARY KEY, v int); INSERT {table} VALUES(1,10)");
            try
            {
                await Execute(waiter, "CREATE TABLE #changes(id int); SET LOCK_TIMEOUT 150");
                await Execute(waiter, abort ? "SET XACT_ABORT ON" : "SET XACT_ABORT OFF");
                await Execute(waiter, "BEGIN TRAN; INSERT #changes VALUES(1); SAVE TRAN checkpoint1");
                await Execute(owner, operation == "schema_read"
                    ? $"BEGIN TRAN; ALTER TABLE {table} ADD held int NULL"
                    : $"BEGIN TRAN; UPDATE {table} SET v=11 WHERE id=1");
                var statement = operation switch
                {
                    "read" or "schema_read" => $"SELECT v FROM {table} WHERE id=1",
                    "delete" => $"DELETE FROM {table} WHERE id=1",
                    "schema" => $"ALTER TABLE {table} ADD extra int NULL",
                    _ => $"UPDATE {table} SET v=42 WHERE id=1"
                };
                var sql = statement + "; INSERT #changes VALUES(2);";
                if (caught)
                    sql = $"BEGIN TRY {sql} END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_STATE(),@@TRANCOUNT,XACT_STATE(); END CATCH";
                try
                {
                    await using var cmd = new SqlCommand(sql, waiter);
                    cmd.CommandTimeout = 5;
                    await using var reader = await cmd.ExecuteReaderAsync();
                    do
                    {
                        while (await reader.ReadAsync())
                            for (int col = 0; col < reader.FieldCount; col++)
                                events.Add((col, reader.GetValue(col)));
                    } while (await reader.NextResultAsync());
                }
                catch (SqlException ex)
                {
                    foreach (SqlError error in ex.Errors) events.Add((error.Number, error.Class, error.State));
                }
                await Execute(owner, "ROLLBACK");
                await using var snapshot = new SqlCommand(
                    $"SELECT @@TRANCOUNT,XACT_STATE(); SELECT id FROM #changes ORDER BY id; SELECT v FROM {table}", waiter);
                await using var state = await snapshot.ExecuteReaderAsync();
                Assert.True(await state.ReadAsync());
                events.Add((state.GetValue(0), state.GetValue(1)));
                Assert.True(await state.NextResultAsync());
                while (await state.ReadAsync()) events.Add(("change", state.GetInt32(0)));
                Assert.True(await state.NextResultAsync());
                Assert.True(await state.ReadAsync());
                events.Add(("value", state.GetInt32(0)));
            }
            finally
            {
                await Execute(owner, "IF @@TRANCOUNT > 0 ROLLBACK");
                await Execute(waiter, "IF @@TRANCOUNT > 0 ROLLBACK");
                await Execute(owner, $"DROP TABLE {table}");
            }
            log.WriteLine($"{reference} {string.Join(" | ", events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true), await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }

    [Theory]
    [InlineData(false, false)]
    [InlineData(false, true)]
    [InlineData(true, false)]
    [InlineData(true, true)]
    public async Task TransactionReadWakeup(bool commit, bool tempWrite)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            await using var owner = new SqlConnection(connectionString);
            await using var reader = new SqlConnection(connectionString);
            await owner.OpenAsync();
            await reader.OpenAsync();
            if (reference) await VerifyReference(owner);
            var table = "dbo.wakeup_" + Guid.NewGuid().ToString("N");
            var events = new List<object>();
            await Execute(owner, $"CREATE TABLE {table}(id int PRIMARY KEY, v int); INSERT {table} VALUES(1,10),(2,20)");
            try
            {
                await Execute(reader, "SET LOCK_TIMEOUT 3000; CREATE TABLE #changes(id int); BEGIN TRAN");
                if (tempWrite) await Execute(reader, "INSERT #changes VALUES(1); SAVE TRAN checkpoint1");
                await Execute(owner, $"BEGIN TRAN; UPDATE {table} SET v=11 WHERE id=1");
                await using var cmd = new SqlCommand($"SELECT v FROM {table} WHERE id=1", reader);
                var pending = cmd.ExecuteScalarAsync();
                await Task.WhenAny(pending, Task.Delay(150));
                events.Add(pending.IsCompleted);
                try { await Execute(owner, commit ? "COMMIT" : "ROLLBACK"); }
                catch
                {
                    await Execute(owner, "IF @@TRANCOUNT > 0 ROLLBACK");
                    await pending;
                    throw;
                }
                events.Add((await pending)!);
                events.Add((await cmd.ExecuteScalarAsync())!);
                if (tempWrite) await Execute(reader, "ROLLBACK TRAN checkpoint1");
                await Execute(reader, "COMMIT");
                events.Add((await cmd.ExecuteScalarAsync())!);
            }
            finally
            {
                await Execute(owner, "IF @@TRANCOUNT > 0 ROLLBACK");
                await Execute(reader, "IF @@TRANCOUNT > 0 ROLLBACK");
                await Execute(owner, $"DROP TABLE {table}");
            }
            log.WriteLine($"{reference} {string.Join(" | ", events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true), await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
