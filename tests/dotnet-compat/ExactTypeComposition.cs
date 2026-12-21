using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("numeric", "numeric")]
    [InlineData("decimal", "decimal")]
    [InlineData("numeric", "decimal")]
    [InlineData("decimal", "numeric")]
    public async Task ExactTypeComposition(string first, string second)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var source = $"(SELECT CAST(1.25 AS {first}(6,2)) AS a, CAST(2.5 AS {second}(8,3)) AS b) AS t";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            foreach (var expr in new[] {
                "SUM(a)", "AVG(a)", "MIN(a)", "MAX(a)", "a+b", "CASE WHEN a>b THEN a ELSE b END",
                "COALESCE(a,b)", "ABS(a)", "CEILING(a)", "FLOOR(a)", "SIGN(a)", "POWER(a,2)",
                "UNION ALL", "UNION", "EXCEPT", "COALESCE(b,a)", "CASE WHEN a<b THEN b ELSE a END",
                $"COALESCE(a,CAST(b AS {second}(6,2)))", $"COALESCE(b,CAST(a AS {first}(8,3)))",
                $"COALESCE(a,CAST(b AS {second}(5,3)))", $"COALESCE(a,CAST(b AS {second}(7,1)))",
                $"COALESCE(a,CAST(b AS {second}(5,2)))", $"COALESCE(a,CAST(b AS {second}(7,2)))"
            })
            {
                var query = expr is "UNION ALL" or "UNION" or "EXCEPT"
                    ? $"SELECT a AS v FROM {source} {expr} SELECT b FROM {source}"
                    : $"SELECT {expr} AS v FROM {source}";
                await using var cmd = new SqlCommand($"""
                    SELECT v, SQL_VARIANT_PROPERTY(v,'BaseType'), SQL_VARIANT_PROPERTY(v,'Precision'),
                           SQL_VARIANT_PROPERTY(v,'Scale'), SQL_VARIANT_PROPERTY(v,'MaxLength')
                    FROM ({query}) AS q ORDER BY v
                    """, client);
                await using var rows = await cmd.ExecuteReaderAsync();
                Assert.True(rows.HasRows);
                while (await rows.ReadAsync())
                {
                    var number = rows.GetSqlDecimal(0);
                    var bits = number.Data;
                    var entry = (expr, number.IsPositive, number.Precision, number.Scale,
                        (bits[0], bits[1], bits[2], bits[3]),
                        rows.GetValue(1), rows.GetValue(2), rows.GetValue(3), rows.GetValue(4));
                    events.Add(entry);
                    log.WriteLine($"{reference} {entry}");
                }
            }
            return events;
        }
        Assert.Equal(await Run(cs,true), await Run(fx.ConnectionString(encrypt:false,pooling:false),false));
    }
}
