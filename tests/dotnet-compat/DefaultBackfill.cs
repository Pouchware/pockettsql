using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("int", "7", false, false)]
    [InlineData("int", "7", false, true)]
    [InlineData("int", "7", true, false)]
    [InlineData("int", "(7+2)", false, false)]
    [InlineData("int", "(7+2)", true, false)]
    [InlineData("int", "(7+2)", false, true)]
    [InlineData("tinyint", "256", false, false)]
    [InlineData("tinyint", "256", true, false)]
    [InlineData("decimal(6,2)", "12.345", true, false)]
    [InlineData("char(5)", "'x'", true, false)]
    [InlineData("varchar(3)", "'abcd'", true, false)]
    [InlineData("date", "'20240231'", true, false)]
    public async Task DefaultBackfill(string type, string expression, bool required, bool withValues)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Backfill{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE {table}(id int PRIMARY KEY); INSERT {table} VALUES(1),(2)");
            try
            {
                var nullable = required ? "NOT NULL" : "NULL";
                var option = withValues ? " WITH VALUES" : "";
                async Task Apply(string sql)
                {
                    try { await Execute(client, sql); events.Add("ok"); }
                    catch (SqlException ex)
                    {
                        foreach (SqlError error in ex.Errors)
                            events.Add((error.Number,error.Class,error.State));
                    }
                }
                await Apply($"ALTER TABLE {table} ADD v {type} {nullable} DEFAULT {expression}{option}");
                await Apply($"INSERT {table}(id) VALUES(3)");
                await using var cmd = new SqlCommand($"SELECT * FROM {table} ORDER BY id", client);
                await using var rows = await cmd.ExecuteReaderAsync();
                events.Add(rows.FieldCount);
                while (await rows.ReadAsync())
                    for (var i=0; i<rows.FieldCount; i++) events.Add(rows.GetValue(i));
            }
            finally { await Execute(client, $"DROP TABLE {table}"); }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
