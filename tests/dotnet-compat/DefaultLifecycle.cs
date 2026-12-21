using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("duplicate")]
    [InlineData("duplicate",true)]
    [InlineData("duplicate",true,true)]
    [InlineData("name",true,true)]
    [InlineData("missing",true,true)]
    [InlineData("identity",true,true)]
    [InlineData("computed",true,true)]
    [InlineData("name",true)]
    [InlineData("missing",true)]
    [InlineData("identity",true)]
    [InlineData("computed",true)]
    [InlineData("missing")]
    [InlineData("computed")]
    [InlineData("name")]
    [InlineData("identity")]
    [InlineData("drop")]
    [InlineData("rollback")]
    [InlineData("catalog")]
    public async Task DefaultLifecycle(string action, bool caught = false, bool nested = false)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var key = Guid.NewGuid().ToString("N");
        var table = $"dbo.DefaultLife{key}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            var initial = action == "catalog" ? "" : $"CONSTRAINT old{key} DEFAULT (7+2)";
            await Execute(client, $"CREATE TABLE {table}(id int IDENTITY PRIMARY KEY, qty int NULL {initial}, extra int NULL, derived AS (qty+1), tag varchar(20) NULL DEFAULT 'x) DEFAULT (')");
            try
            {
                if (action == "catalog") await Execute(client, $"ALTER TABLE {table} ADD CONSTRAINT old{key} DEFAULT 9 FOR qty");
                await Execute(client, $"INSERT {table} DEFAULT VALUES");
                if (action == "rollback") await Execute(client, "BEGIN TRAN");
                var change = action switch {
                    "computed" => $"ADD CONSTRAINT new{key} DEFAULT 17 FOR derived",
                    "name" => $"ADD CONSTRAINT old{key} DEFAULT 17 FOR extra",
                    "missing" => $"ADD CONSTRAINT new{key} DEFAULT 17 FOR missing",
                    "identity" => $"ADD CONSTRAINT new{key} DEFAULT 17 FOR id",
                    "duplicate" => $"ADD CONSTRAINT new{key} DEFAULT 17 FOR qty",
                    _ => $"DROP CONSTRAINT old{key}"
                };
                var ddl = $"ALTER TABLE {table} {change}";
                if (nested) ddl = $"EXEC(N'{ddl}')";
                try
                {
                    if (caught)
                    {
                        await using var probe = new SqlCommand(
                            $"BEGIN TRY {ddl}; END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_SEVERITY(),ERROR_STATE(),@@ERROR; END CATCH", client);
                        await using var row = await probe.ExecuteReaderAsync();
                        Assert.True(await row.ReadAsync());
                        events.Add((row.GetValue(0),row.GetValue(1),row.GetValue(2),row.GetValue(3)));
                    }
                    else await Execute(client, ddl);
                }
                catch (SqlException failure)
                {
                    foreach (SqlError error in failure.Errors)
                    {
                        log.WriteLine($"{reference} {error.Number} {error.Message}");
                        events.Add((error.Number, error.Class, error.State, error.Message));
                    }
                }
                if (action == "rollback") await Execute(client, "ROLLBACK");
                await Execute(client, $"INSERT {table} DEFAULT VALUES");
                await using var cmd = new SqlCommand(
                    $"SELECT id,qty,tag FROM {table} ORDER BY id; SELECT name,definition FROM sys.default_constraints WHERE parent_object_id=OBJECT_ID('{table}') AND parent_column_id=2", client);
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync()) events.Add((rows.GetValue(0),rows.GetValue(1),rows.GetValue(2)));
                Assert.True(await rows.NextResultAsync());
                while (await rows.ReadAsync()) events.Add((rows.GetValue(0),rows.GetValue(1)));
            }
            finally { await Execute(client, $"DROP TABLE {table}"); }
            log.WriteLine($"{reference} {events[0]}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
