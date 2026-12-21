using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false, false, false)]
    [InlineData(true, false, false)]
    [InlineData(true, true, false)]
    [InlineData(false, false, true)]
    [InlineData(true, false, true)]
    [InlineData(true, true, true)]
    public Task MarsDatabaseScope(bool large, bool drain, bool temp)
        => DatabaseScope(large, drain, temp, false, true);

    [Theory]
    [InlineData(false, false)]
    [InlineData(true, false)]
    [InlineData(true, true)]
    public Task MarsDatabaseScopePrepared(bool mars, bool large)
        => DatabaseScope(large, false, true, true, mars);

    private async Task DatabaseScope(bool large, bool drain, bool temp, bool prepare, bool mars)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var tag = $"Scope{Guid.NewGuid():N}";
        var databases = new[] { tag + "A", tag + "B" };
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var admin = new SqlConnection(connectionString);
            await admin.OpenAsync();
            if (reference) await VerifyReference(admin);
            var created = new List<string>();
            try
            {
                foreach (var db in databases)
                {
                    await Execute(admin, $"CREATE DATABASE [{db}]");
                    created.Add(db);
                    await Execute(admin, $"USE [{db}]; CREATE TABLE dbo.Target(v int); USE master");
                }
                await using var client = new SqlConnection(new SqlConnectionStringBuilder(connectionString)
                    { InitialCatalog = databases[0], Pooling = false, MultipleActiveResultSets = mars, PacketSize = 4096 }.ConnectionString);
                await client.OpenAsync();
                if (temp) await Execute(client, "CREATE TABLE #prior(id int IDENTITY(3,2),v int); INSERT #prior(v) VALUES(8)");
                await using var prepared = new SqlCommand("INSERT dbo.Target VALUES(@v); SELECT DB_NAME()", client);
                var parameter = prepared.Parameters.Add("@v", System.Data.SqlDbType.Int);
                if (prepare) prepared.Prepare();
                async Task Write(int n)
                {
                    await using var cmd = new SqlCommand(
                        $"INSERT dbo.Target VALUES({n}); SELECT DB_NAME()", client);
                    parameter.Value = n;
                    try { events.Add((string)(await (prepare ? prepared : cmd).ExecuteScalarAsync())!); }
                    catch (SqlException ex) when (prepare)
                    {
                        foreach (SqlError error in ex.Errors)
                            events.Add((error.Number, error.Class, error.State, error.Message));
                    }
                }
                await Write(1);
                var values = string.Join(",", Enumerable.Range(1, large ? 96 : 1).Select(i => $"({i})"));
                await using var read = new SqlCommand(
                    $"USE [{databases[1]}]; SELECT DB_NAME(),n,REPLICATE(N'x',{(large ? 3900 : 1)}) FROM (VALUES {values}) AS v(n) ORDER BY n", client);
                await using var cursor = await read.ExecuteReaderAsync();
                Assert.True(await cursor.ReadAsync());
                events.Add(cursor.GetString(0));
                if (!mars) await cursor.CloseAsync();
                await Write(2);
                if (drain)
                    while (await cursor.ReadAsync()) Assert.Equal(databases[1], cursor.GetString(0));
                await cursor.CloseAsync();
                await Write(3);
                if (prepare)
                {
                    await Execute(client, $"USE [{databases[0]}]");
                    await Write(4);
                }
                if (temp)
                {
                    await using var t = new SqlCommand("INSERT #prior(v) VALUES(9); SELECT id,v FROM #prior ORDER BY id", client);
                    await using var rows = await t.ExecuteReaderAsync();
                    while (await rows.ReadAsync()) events.Add((rows.GetInt32(0), rows.GetInt32(1)));
                }
                foreach (var db in databases)
                {
                    await using var cmd = new SqlCommand($"USE [{db}]; SELECT v FROM dbo.Target ORDER BY v", admin);
                    await using var rows = await cmd.ExecuteReaderAsync();
                    while (await rows.ReadAsync()) events.Add((db, rows.GetInt32(0)));
                }
                log.WriteLine(string.Join(Environment.NewLine, events));
                return events;
            }
            finally
            {
                await Execute(admin, "USE master");
                foreach (var db in created)
                {
                    for (int i = 0; ; i++)
                    {
                        try { await Execute(admin, $"DROP DATABASE [{db}]"); break; }
                        catch (SqlException e) when (e.Number == 3702 && i < 5) { await Task.Delay(50 << i); }
                    }
                }
            }
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false,pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
