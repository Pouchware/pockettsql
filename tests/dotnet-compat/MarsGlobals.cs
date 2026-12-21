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
    [InlineData(true, true, true, true)]
    [InlineData(false, false, true, true)]
    public async Task MarsGlobals(bool mars, bool large, bool fetch, bool exhaust = false)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(new SqlConnectionStringBuilder(connectionString)
                { MultipleActiveResultSets = mars, Pooling = false, PacketSize = 4096 }.ConnectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            async Task Observe()
            {
                await using var command = new SqlCommand(
                    "SELECT @@ROWCOUNT, @@ERROR, @@IDENTITY, SCOPE_IDENTITY(), @@FETCH_STATUS, @@CURSOR_ROWS", client);
                await using var row = await command.ExecuteReaderAsync();
                Assert.True(await row.ReadAsync());
                events.Add((row.GetValue(0), row.GetValue(1), row.GetValue(2), row.GetValue(3), row.GetValue(4), row.GetValue(5)));
                Assert.False(await row.ReadAsync());
            }
            await Execute(client, "CREATE TABLE #items(id int IDENTITY(7,3), v int); INSERT #items(v) VALUES(1),(2)");
            await Observe();
            var values = string.Join(",", Enumerable.Range(1, large ? 96 : 1).Select(n => $"({n})"));
            var fetchSql = fetch ? "DECLARE c CURSOR LOCAL STATIC FOR SELECT v FROM #items ORDER BY v; OPEN c; DECLARE @n int; FETCH NEXT FROM c INTO @n; " : "";
            if (exhaust) fetchSql += "FETCH ABSOLUTE 42 FROM c INTO @n; ";
            await using var command = new SqlCommand(
                "INSERT #items(v) VALUES(3); " + fetchSql +
                $"SELECT n, REPLICATE(N'x',{(large ? 3900 : 1)}) FROM (VALUES {values}) AS v(n) ORDER BY n", client);
            await using var reader = await command.ExecuteReaderAsync();
            Assert.True(await reader.ReadAsync());
            if (mars)
            {
                await Observe();
                await Execute(client, "INSERT #items(v) VALUES(4),(5),(6)");
                await Observe();
            }
            while (await reader.ReadAsync()) { }
            await reader.CloseAsync();
            await Observe();
            await Execute(client, "CREATE TABLE #plain(v int); INSERT #plain VALUES(9)");
            await Observe();
            await using var contents = new SqlCommand("SELECT id,v FROM #items ORDER BY id", client);
            await using var data = await contents.ExecuteReaderAsync();
            while (await data.ReadAsync()) events.Add((data.GetInt32(0), data.GetInt32(1)));
            log.WriteLine(string.Join(Environment.NewLine, events));
            return events;
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false,pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
