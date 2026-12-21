using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task LegacyLobIdentity()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, "CREATE TABLE #lob(id int, a text, b ntext, c image)");
            try
            {
                await Execute(client, "INSERT #lob VALUES(1,'abc',N'ş😀',0x0001ff),(2,NULL,NULL,NULL)");
                await using var cmd = new SqlCommand("SELECT a,b,c FROM #lob ORDER BY id",client);
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync())
                    for (var i = 0; i < rows.FieldCount; i++)
                        events.Add((rows.GetDataTypeName(i),System.Text.Json.JsonSerializer.Serialize(Cell(rows,i))));
            }
            finally { await Execute(client,"DROP TABLE #lob"); }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }

    [Theory]
    [InlineData("SUM")]
    [InlineData("AVG")]
    [InlineData("MIN")]
    [InlineData("MAX")]
    public async Task AggregateDomains(string operation)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            foreach (var type in new[] { "bit", "varchar(10)", "nvarchar(10)", "binary(2)", "varbinary(2)",
                "date", "datetime", "time", "uniqueidentifier", "sql_variant", "xml", "text", "ntext", "image", "varchar(max)", "nvarchar(max)", "varbinary(max)" })
            {
                await Execute(client, $"CREATE TABLE #domains(v {type})");
                try
                {
                    await using var cmd = new SqlCommand($"SELECT {operation}(v) FROM #domains", client);
                    await using var rows = await cmd.ExecuteReaderAsync();
                    Assert.True(await rows.ReadAsync());
                    events.Add((type, rows.GetDataTypeName(0), rows.IsDBNull(0)));
                }
                catch (SqlException e) { events.Add((type, e.Number, e.Class, e.State)); }
                finally { await Execute(client, "DROP TABLE #domains"); }
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
