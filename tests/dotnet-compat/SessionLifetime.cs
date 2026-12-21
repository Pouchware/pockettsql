using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false, false, false)]
    [InlineData(false, true, false)]
    [InlineData(true, false, false)]
    [InlineData(true, true, false)]
    [InlineData(false, false, true)]
    [InlineData(false, true, true)]
    [InlineData(true, false, true)]
    [InlineData(true, true, true)]
    public async Task AbandonedBatchAllocations(bool mars, bool pool, bool rpc)
        => await CheckLifetime(mars, pool, rpc, false);

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task AbandonedBatchAllocationsImplicit(bool mars)
        => await CheckLifetime(mars, true, false, true);

    private async Task CheckLifetime(bool mars, bool pool, bool rpc, bool implicitTx)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"Lifetime{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var owner = new SqlConnection(connectionString);
            await owner.OpenAsync();
            if (reference) await VerifyReference(owner);
            var settings = new SqlConnectionStringBuilder(connectionString)
            {
                ApplicationName = name,
                Pooling = pool,
                MaxPoolSize = 1,
                MultipleActiveResultSets = mars
            };
            await using var client = new SqlConnection(settings.ConnectionString);
            await Execute(owner, $"CREATE TABLE dbo.{name}(id int IDENTITY(1,1),v int,rv rowversion)");
            try
            {
                await client.OpenAsync();
                var original = client.ClientConnectionId;
                await Execute(client, "CREATE TABLE #local(k int)");
                byte[]? first = null;
                try
                {
                    var begin = implicitTx ? "SET IMPLICIT_TRANSACTIONS ON" : "BEGIN TRANSACTION";
                    await using var cmd = new SqlCommand(
                        $"{begin}; INSERT dbo.{name}(v) VALUES({(rpc ? "@v" : "17")}); SELECT id,rv,@@TRANCOUNT FROM dbo.{name}", client);
                    if (rpc) cmd.Parameters.Add("@v", System.Data.SqlDbType.Int).Value = 17;
                    await using var rows = await cmd.ExecuteReaderAsync();
                    do
                    {
                        while (await rows.ReadAsync())
                        {
                            events.Add((rows.GetInt32(0), rows.GetInt32(2)));
                            first = rows.GetFieldValue<byte[]>(1);
                            Assert.Equal(8, first.Length);
                        }
                    } while (await rows.NextResultAsync());
                    events.Add(rows.RecordsAffected);
                }
                catch (SqlException ex)
                {
                    foreach (SqlError error in ex.Errors)
                        events.Add((error.Number, error.Class, error.State, error.Message));
                }
                // Closing or resetting the connection must not hide the
                // difference between batch-end and disconnect rollback.
                await using (var before = new SqlCommand("SELECT @@TRANCOUNT, XACT_STATE()", client))
                await using (var rows = await before.ExecuteReaderAsync())
                {
                    Assert.True(await rows.ReadAsync());
                    events.Add((rows.GetInt32(0), rows.GetValue(1)));
                    Assert.False(await rows.ReadAsync());
                }
                await client.CloseAsync();
                await client.OpenAsync();
                Assert.Equal(pool, original == client.ClientConnectionId);
                await using (var state = new SqlCommand("SELECT @@TRANCOUNT, XACT_STATE(), OBJECT_ID(N'tempdb..#local')", client))
                await using (var rows = await state.ExecuteReaderAsync())
                {
                    Assert.True(await rows.ReadAsync());
                    events.Add((rows.GetInt32(0), rows.GetValue(1), rows.IsDBNull(2)));
                    Assert.False(await rows.ReadAsync());
                }
                events.Add(await Execute(owner, $"INSERT dbo.{name}(v) VALUES(23)"));
                await using var verify = new SqlCommand($"SELECT id,v,rv FROM dbo.{name} ORDER BY id", owner);
                await using var result = await verify.ExecuteReaderAsync();
                while (await result.ReadAsync())
                {
                    var stamp = result.GetFieldValue<byte[]>(2);
                    Assert.Equal(8, stamp.Length);
                    events.Add((result.GetInt32(0), result.GetInt32(1), first != null && stamp.AsSpan().SequenceCompareTo(first) > 0));
                }
                log.WriteLine(string.Join(Environment.NewLine, events));
                return events;
            }
            finally
            {
                await client.CloseAsync();
                if (pool) SqlConnection.ClearPool(client);
                await Execute(owner, $"DROP TABLE dbo.{name}");
            }
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false, pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
