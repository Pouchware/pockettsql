using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("CREATE")]
    [InlineData("ADD")]
    [InlineData("CONSTRAINT")]
    public async Task DefaultAssignments(string kind)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Defaults{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            const string columns = "qty int NULL DEFAULT (7+2), label nvarchar(20) NULL DEFAULT N'a?1''b'";
            var initial = kind switch {
                "CREATE" => ", " + columns,
                "ADD" => "",
                _ => ", qty int NULL, label nvarchar(20) NULL"
            };
            await Execute(client, $"CREATE TABLE {table}(id int IDENTITY PRIMARY KEY, marker int NULL{initial})");
            try
            {
                if (kind == "ADD") await Execute(client, $"ALTER TABLE {table} ADD {columns}");
                if (kind == "CONSTRAINT")
                {
                    await Execute(client, $"ALTER TABLE {table} ADD DEFAULT (7+2) FOR qty");
                    await Execute(client, $"ALTER TABLE {table} ADD DEFAULT N'a?1''b' FOR label");
                }
                await Execute(client, $"INSERT {table} DEFAULT VALUES");
                await Execute(client, $"INSERT {table}(marker) VALUES(1),(2)");
                await Execute(client, $"INSERT {table}(marker,qty,label) VALUES(3,DEFAULT,DEFAULT),(4,NULL,NULL),(5,12,'')");
                await Execute(client, $"INSERT {table}(marker) SELECT 6 UNION ALL SELECT 7");
                await using var cmd = new SqlCommand($"SELECT id,marker,qty,label FROM {table} ORDER BY id", client);
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync())
                    events.Add((rows.GetValue(0),rows.GetValue(1),rows.GetValue(2),rows.GetValue(3)));
            }
            finally { await Execute(client, $"DROP TABLE {table}"); }
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
