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
    [InlineData("int", "7", false, true, "existing")]
    [InlineData("tinyint", "256", false, true, "existing")]
    [InlineData("int", "7", true, false, "referenced")]
    [InlineData("int", "(7+2)", true, false, "referenced")]
    [InlineData("int", "(7+2)", false, true, "referenced")]
    [InlineData("tinyint", "(255+1)", true, false, "referenced")]
    [InlineData("uniqueidentifier", "NEWID()", true, false, "referenced")]
    [InlineData("int", "NULL", true, false)]
    [InlineData("int", "NULL", true, false, "empty")]
    [InlineData("tinyint", "256", true, false, "empty")]
    [InlineData("int", "7", true, false, "generated")]
    [InlineData("int", "(7+2)", true, false, "rowid")]
    public async Task DefaultBackfill(string type, string expression, bool required, bool withValues, string mode = "ordinary")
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
            var extra = mode switch
            {
                "existing" => $", v {type} NULL",
                "generated" => ", doubled AS (id * 2)",
                _ => ""
            };
            await Execute(client, $"CREATE TABLE {table}(id int PRIMARY KEY{extra})");
            try
            {
                if (mode != "empty") await Execute(client, $"INSERT {table}(id) VALUES(1),(2)");
                if (mode == "existing") await Execute(client, $"UPDATE {table} SET v=4 WHERE id=2");
                if (mode == "referenced") await Execute(client, $"CREATE TABLE {table}Child (pid int REFERENCES {table}(id) ON DELETE CASCADE); INSERT {table}Child VALUES(1)");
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
                var field = mode == "rowid" ? "rowid" : "v";
                await Apply(mode == "existing"
                    ? $"ALTER TABLE {table} ADD DEFAULT {expression} FOR v{option}"
                    : $"ALTER TABLE {table} ADD {field} {type} {nullable} DEFAULT {expression}{option}");
                await Apply($"INSERT {table}(id) VALUES(3)");
                if (mode == "referenced")
                {
                    await using var child = new SqlCommand($"SELECT pid FROM {table}Child ORDER BY pid", client);
                    await using var children = await child.ExecuteReaderAsync();
                    while (await children.ReadAsync()) events.Add(children.GetInt32(0));
                }
                var query = type == "uniqueidentifier"
                    ? $"SELECT COUNT(*), COUNT(v), COUNT(DISTINCT v) FROM {table}"
                    : $"SELECT * FROM {table} ORDER BY id";
                await using var cmd = new SqlCommand(query, client);
                await using var rows = await cmd.ExecuteReaderAsync();
                events.Add(rows.FieldCount);
                while (await rows.ReadAsync())
                    for (var i=0; i<rows.FieldCount; i++) events.Add(rows.GetValue(i));
                await rows.CloseAsync();
                if (mode == "referenced")
                {
                    await Apply($"INSERT {table}Child VALUES(999)");
                    await Apply($"DELETE FROM {table} WHERE id=1");
                    await using var check = new SqlCommand($"SELECT COUNT(*) FROM {table}Child", client);
                    events.Add((int)(await check.ExecuteScalarAsync())!);
                }
            }
            finally
            {
                if (mode == "referenced") await Execute(client, $"DROP TABLE IF EXISTS {table}Child");
                await Execute(client, $"DROP TABLE {table}");
            }
            log.WriteLine($"{reference} {string.Join(", ",events)}");
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
