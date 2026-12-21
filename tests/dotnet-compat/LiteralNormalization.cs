using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(3999,true)]
    [InlineData(4000,true)]
    [InlineData(4001,true)]
    [InlineData(4001,false)]
    [InlineData(4030,true)]
    public async Task LiteralNormalization(int length,bool unicode)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = "L"+Guid.NewGuid().ToString("N")[..10];
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(v nvarchar(max))");
            try
            {
                var prefix = unicode ? "N" : "";
                var text = new string('a',length-1);
                if (length > 4000)
                    await Execute(client, $"INSERT {table} VALUES(N'{text[..4000]}')");
                foreach (var suffix in new[] { "X", "Y" })
                {
                    await Execute(client,$"INSERT {table} VALUES({prefix}'{text}{suffix}')");
                    await using var cmd = new SqlCommand($"SELECT v FROM {table} WHERE v={prefix}'{text}{suffix}'",client);
                    await using var reader = await cmd.ExecuteReaderAsync();
                    events.Add("match");
                    while (await reader.ReadAsync()) events.Add(reader.GetString(0));
                }
                await using (var delete = new SqlCommand($"DELETE FROM {table} WHERE v={prefix}'{text}Y'",client))
                    events.Add(await delete.ExecuteNonQueryAsync());
                await using var inspect = new SqlCommand($"SELECT v FROM {table} ORDER BY v",client);
                await using var all = await inspect.ExecuteReaderAsync();
                events.Add("stored");
                while (await all.ReadAsync()) events.Add(all.GetString(0));
            }
            finally { await Execute(client,$"DROP TABLE {table}"); }
            log.WriteLine($"{reference} {string.Join(", ", events.Select(e => e is string s && s.Length > 10 ? s.Length + s[^1..] : e))}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
