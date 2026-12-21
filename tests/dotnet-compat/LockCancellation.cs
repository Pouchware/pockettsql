using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    public static TheoryData<bool, bool, bool, bool> CancellationCases
    {
        get
        {
            var cases = new TheoryData<bool, bool, bool, bool>();
            for (int mask = 0; mask < 16; mask++)
                cases.Add((mask & 1) != 0, (mask & 2) != 0, (mask & 4) != 0, (mask & 8) != 0);
            return cases;
        }
    }

    [Theory]
    [MemberData(nameof(CancellationCases))]
    public async Task CancelBlockedWrite(bool schema, bool rpc, bool transaction, bool abort)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"Wait{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            await using var owner = new SqlConnection(connectionString);
            await using var writer = new SqlConnection(connectionString);
            await owner.OpenAsync();
            await writer.OpenAsync();
            if (reference) await VerifyReference(owner);
            var events = new List<object>();
            await Execute(owner, $"CREATE TABLE dbo.{name}(k int PRIMARY KEY,v int); INSERT dbo.{name} VALUES(1,10)");
            try
            {
                await Execute(writer, abort ? "SET XACT_ABORT ON" : "SET XACT_ABORT OFF");
                if (transaction) await Execute(writer, "BEGIN TRANSACTION");
                else if (!rpc) await Execute(writer, "SET LOCK_TIMEOUT 5000");
                await using var cmd = new SqlCommand($"UPDATE dbo.{name} SET v=v+{(rpc ? "@v" : "100")} WHERE k=1", writer);
                if (rpc) cmd.Parameters.Add("@v", System.Data.SqlDbType.Int).Value = 100;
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
                await using (var state = new SqlCommand("SELECT @@TRANCOUNT, XACT_STATE()", writer))
                await using (var result = await state.ExecuteReaderAsync())
                {
                    Assert.True(await result.ReadAsync());
                    events.Add((result.GetInt32(0), result.GetValue(1)));
                }
                await Execute(writer, "IF @@TRANCOUNT > 0 ROLLBACK");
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
