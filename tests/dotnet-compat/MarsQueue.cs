using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false, false)]
    [InlineData(false, true)]
    [InlineData(true, false)]
    [InlineData(true, true)]
    public Task MarsCancelSibling(bool cancelFirst, bool rpc)
        => CheckSibling(cancelFirst, rpc, false);

    [Theory]
    [InlineData(false, false)]
    [InlineData(false, true)]
    [InlineData(true, false)]
    [InlineData(true, true)]
    public Task MarsCancelSiblingTransaction(bool cancelFirst, bool rpc)
        => CheckSibling(cancelFirst, rpc, true);

    private async Task CheckSibling(bool cancelFirst, bool rpc, bool transaction)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"Queue{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var owner = new SqlConnection(connectionString);
            await using var writer = new SqlConnection(new SqlConnectionStringBuilder(connectionString)
                { MultipleActiveResultSets = true, Pooling = false }.ConnectionString);
            await owner.OpenAsync();
            await writer.OpenAsync();
            if (reference) await VerifyReference(owner);
            await Execute(owner, $"CREATE TABLE dbo.{name}(id int PRIMARY KEY,v int); INSERT dbo.{name} VALUES(1,0)");
            try
            {
                using var tx = transaction ? writer.BeginTransaction() : null;
                SqlCommand Command(int delta, bool useRpc)
                {
                    var arg = useRpc ? "@delta" : delta.ToString();
                    var cmd = new SqlCommand($"UPDATE dbo.{name} SET v=v+{arg} WHERE id=1", writer, tx);
                    if (useRpc) cmd.Parameters.Add("@delta", System.Data.SqlDbType.Int).Value = delta;
                    return cmd;
                }
                await using var first = Command(1, cancelFirst == rpc);
                await using var second = Command(100, cancelFirst != rpc);
                await Execute(owner, $"BEGIN TRAN; SELECT id FROM dbo.{name} WITH (HOLDLOCK)");
                Task<int> a, b;
                try
                {
                    a = first.ExecuteNonQueryAsync();
                    await Task.Delay(150);
                    Assert.False(a.IsCompleted);
                    b = second.ExecuteNonQueryAsync();
                    await Task.Delay(150);
                    Assert.False(b.IsCompleted);
                    (cancelFirst ? first : second).Cancel();
                    var target = cancelFirst ? a : b;
                    events.Add(await Task.WhenAny(target, Task.Delay(600)) == target);
                    events.Add((cancelFirst ? b : a).IsCompleted);
                }
                finally { await Execute(owner, "ROLLBACK"); }
                foreach (var command in new[] { a, b })
                {
                    try { events.Add(await command.WaitAsync(TimeSpan.FromSeconds(5))); }
                    catch (SqlException ex)
                    {
                        foreach (SqlError error in ex.Errors)
                            events.Add((error.Number, error.Class, error.State, error.Message));
                    }
                }
                if (tx != null)
                {
                    events.Add(tx.Connection != null);
                    if (tx.Connection != null)
                    {
                        await using var state = new SqlCommand("SELECT @@TRANCOUNT, XACT_STATE()", writer, tx);
                        await using (var cursor = await state.ExecuteReaderAsync())
                        {
                            Assert.True(await cursor.ReadAsync());
                            events.Add((cursor.GetInt32(0), cursor.GetValue(1)));
                        }
                        tx.Commit();
                    }
                }
                await using var read = new SqlCommand($"SELECT v FROM dbo.{name} WHERE id=1", owner);
                events.Add((int)(await read.ExecuteScalarAsync())!);
                events.Add(await Execute(writer, $"UPDATE dbo.{name} SET v=v+10 WHERE id=1"));
                events.Add((int)(await read.ExecuteScalarAsync())!);
                log.WriteLine(string.Join(Environment.NewLine, events));
                return events;
            }
            finally { await Execute(owner, $"DROP TABLE dbo.{name}"); }
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false,pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
