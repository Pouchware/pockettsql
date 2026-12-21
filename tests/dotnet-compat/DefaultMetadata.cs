using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("int","7")]
    [InlineData("int","(7+2)")]
    [InlineData("int","((-12))")]
    [InlineData("nvarchar(30)","N'a?1''b'")]
    [InlineData("nvarchar(30)","'abc'")]
    [InlineData("datetime","GETDATE()")]
    [InlineData("decimal(10,2)","12.34")]
    [InlineData("int","NULL")]
    public async Task DefaultMetadata(string type, string expression)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var key = Guid.NewGuid().ToString("N");
        var table = $"dbo.TestDefs{key}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(a {type} NULL CONSTRAINT dfA{key} DEFAULT {expression}, b {type} NULL)");
            try
            {
                await Execute(client, $"ALTER TABLE {table} ADD CONSTRAINT dfB{key} DEFAULT {expression} FOR b");
                await Execute(client, $"ALTER TABLE {table} ADD c {type} NULL DEFAULT {expression}");
                await using var cmd = new SqlCommand(
                    $"SELECT definition,is_system_named,name,parent_column_id FROM sys.default_constraints WHERE parent_object_id=OBJECT_ID('{table}') ORDER BY parent_column_id",client);
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync())
                    events.Add((rows.GetValue(0), rows.GetValue(1), rows.GetInt32(3) == 3 ? null : rows.GetString(2), rows.GetInt32(3)));
                Assert.Equal(3, events.Count);
            }
            finally { await Execute(client, $"DROP TABLE {table}"); }
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
