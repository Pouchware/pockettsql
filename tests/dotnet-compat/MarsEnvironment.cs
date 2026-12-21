using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false, false, false)]
    [InlineData(true, false, false)]
    [InlineData(true, true, false)]
    [InlineData(true, true, true)]
    [InlineData(true, false, true)]
    public Task MarsEnvironment(bool large, bool replace, bool drain)
        => CheckEnvironment(large, replace, drain, false);

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public Task MarsEnvironmentContext(bool large)
        => CheckEnvironment(large, true, false, true);

    private async Task CheckEnvironment(bool large, bool replace, bool drain, bool context)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(new SqlConnectionStringBuilder(connectionString)
                { MultipleActiveResultSets = true, Pooling = false, PacketSize = 4096 }.ConnectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            async Task Observe()
            {
                await using var query = new SqlCommand(
                    context ? "SELECT @@TEXTSIZE, CONTEXT_INFO(), @@DATEFIRST, @@LOCK_TIMEOUT" :
                    "SELECT @@DATEFIRST, @@LOCK_TIMEOUT, @@OPTIONS & 16896, DATEPART(weekday,CAST('20240107' AS date))", client);
                await using var row = await query.ExecuteReaderAsync();
                Assert.True(await row.ReadAsync());
                events.Add((row.GetValue(0), context ? Convert.ToHexString(row.GetFieldValue<byte[]>(1)) : row.GetValue(1),
                            row.GetValue(2), row.GetValue(3)));
                Assert.False(await row.ReadAsync());
            }
            await Execute(client, (context ? "SET CONTEXT_INFO 0x01; SET TEXTSIZE 12000; " : "") + "SET DATEFIRST 1; SET LOCK_TIMEOUT 111; SET XACT_ABORT OFF; SET NOCOUNT OFF");
            await Observe();
            var values = string.Join(",", Enumerable.Range(1, large ? 96 : 1).Select(n => $"({n})"));
            await using var read = new SqlCommand(
                (context ? "SET CONTEXT_INFO 0x03; SET TEXTSIZE 13000; " : "") + "SET DATEFIRST 3; SET LOCK_TIMEOUT 333; SET XACT_ABORT ON; SET NOCOUNT ON; " +
                $"SELECT n, REPLICATE(N'x',{(large ? 3900 : 1)}) FROM (VALUES {values}) AS src(n) ORDER BY n", client);
            await using var cursor = await read.ExecuteReaderAsync();
            Assert.True(await cursor.ReadAsync());
            await Observe();
            if (replace)
            {
                await Execute(client, (context ? "SET CONTEXT_INFO 0x05; SET TEXTSIZE 15000; " : "") + "SET DATEFIRST 5; SET LOCK_TIMEOUT 555; SET XACT_ABORT OFF; SET NOCOUNT ON");
                await Observe();
            }
            if (drain)
            {
                int count = 1;
                while (await cursor.ReadAsync()) Assert.Equal(++count, cursor.GetInt32(0));
                Assert.Equal(96, count);
            }
            await cursor.CloseAsync();
            await Observe();
            log.WriteLine(string.Join(Environment.NewLine, events));
            return events;
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false, pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
