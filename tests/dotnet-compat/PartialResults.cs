using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task CaughtProjectionErrors()
    {
        async Task<List<string>> Read(SqlConnection conn)
        {
            await Execute(conn, "CREATE TABLE #nums(k int PRIMARY KEY, v int); INSERT #nums VALUES(1,42),(2,-2147483648)");
            var events = new List<string>();
            foreach (var sql in new[] {
                "SELECT ABS(v) AS a FROM #nums WHERE k=2",
                "SELECT ABS(v) AS a FROM #nums ORDER BY k",
                "SELECT 1/0 AS a",
                "SELECT CAST('bad' AS int) AS a"
            })
            {
                events.Add(sql);
                await using var cmd = new SqlCommand(
                    $"BEGIN TRY {sql}; END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS caught; END CATCH", conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                do
                {
                    if (reader.FieldCount == 0) continue;
                    events.Add(reader.GetName(0));
                    while (await reader.ReadAsync()) events.Add(reader.GetInt32(0).ToString());
                } while (await reader.NextResultAsync());
            }
            return events;
        }

        var cs = ReferenceConnection();
        if (cs == null) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        var expected = await Read(reference);
        log.WriteLine(string.Join(" | ", expected));
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await Read(local);
        log.WriteLine(string.Join(" | ", actual));
        Assert.Equal(expected, actual);
    }
}
