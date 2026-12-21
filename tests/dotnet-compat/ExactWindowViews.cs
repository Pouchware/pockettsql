using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("numeric", false)]
    [InlineData("numeric", true)]
    [InlineData("decimal", false)]
    [InlineData("decimal", true)]
    [InlineData("money", false)]
    [InlineData("money", true)]
    [InlineData("smallmoney", false)]
    [InlineData("smallmoney", true)]
    [InlineData("numeric", false, true)]
    [InlineData("decimal", false, true)]
    [InlineData("money", false, true)]
    [InlineData("smallmoney", false, true)]
    public async Task ExactWindowViews(string family, bool persisted, bool grouped = false)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = "W" + Guid.NewGuid().ToString("N")[..12];
        var view = name + "V";
        var currency = family is "money" or "smallmoney";
        var domain = currency ? family : $"{family}(32,5)";
        var values = currency
            ? "(1,1,NULL),(2,1,12345.1234),(3,1,-12345.1233),(4,1,NULL),(5,1,-0.0003),(6,2,NULL),(7,3,1),(8,3,2),(9,3,2)"
            : "(1,1,NULL),(2,1,9007199254740993.12345),(3,1,-9007199254740993.12344),(4,1,NULL),(5,1,-0.00002),(6,2,NULL),(7,3,1),(8,3,2),(9,3,2)";
        var query = $"""
            SELECT id, amount,
                SUM(amount) OVER (PARTITION BY grp ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS moving,
                AVG(amount) OVER (PARTITION BY grp ORDER BY id ROWS UNBOUNDED PRECEDING) AS running,
                MIN(amount) OVER (PARTITION BY grp) AS smallest,
                MAX(amount) OVER (PARTITION BY grp) AS largest
            FROM dbo.{name}
            """;
        if (grouped)
            query = $"""
                SELECT grp AS id, MIN(amount) AS amount, SUM(amount) AS moving, AVG(amount) AS running,
                       MIN(amount) AS smallest, MAX(amount) AS largest
                FROM dbo.{name} GROUP BY grp
                """;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE TABLE dbo.{name}(id int PRIMARY KEY,grp int,amount {domain})");
            try
            {
                await Execute(client, $"INSERT dbo.{name} VALUES {values}");
                if (persisted) await Execute(client, $"CREATE VIEW dbo.{view} AS {query}");
                if (grouped)
                {
                    await using var direct = new SqlCommand(query + " ORDER BY grp", client);
                    await using var groupedRows = await direct.ExecuteReaderAsync();
                    var metadata = groupedRows.GetSchemaTable()!;
                    for (var i = 1; i < groupedRows.FieldCount; i++)
                        events.Add((i, metadata.Rows[i]["NumericPrecision"], metadata.Rows[i]["NumericScale"]));
                    while (await groupedRows.ReadAsync())
                        for (var i = 1; i < groupedRows.FieldCount; i++)
                            events.Add((groupedRows.GetInt32(0), i, System.Text.Json.JsonSerializer.Serialize(Cell(groupedRows,i))));
                }
                var source = persisted ? $"dbo.{view}" : $"({query}) AS q";
                foreach (var col in new[] { "amount", "moving", "running", "smallest", "largest" })
                {
                    await using var cmd = new SqlCommand($"""
                        SELECT id,{col},SQL_VARIANT_PROPERTY({col},'BaseType') FROM {source} ORDER BY id
                        """,client);
                    await using var rows = await cmd.ExecuteReaderAsync();
                    var schema = rows.GetSchemaTable()!.Rows[1];
                    events.Add((col, schema["NumericPrecision"], schema["NumericScale"], schema["AllowDBNull"]));
                    while (await rows.ReadAsync())
                    {
                        var value = System.Text.Json.JsonSerializer.Serialize(Cell(rows,1));
                        events.Add((col,rows.GetInt32(0),value,rows.GetValue(2)));
                    }
                }
            }
            finally
            {
                if (persisted) await Execute(client, $"DROP VIEW IF EXISTS dbo.{view}");
                await Execute(client, $"DROP TABLE dbo.{name}");
            }
            foreach (var entry in events) log.WriteLine($"{reference} {entry}");
            return events;
        }
        Assert.Equal(await Run(cs,true),await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
