using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task InsertIdentityScopes()
    {
        async Task<List<(string sql, int? scope, int? connection)>> Run(SqlConnection conn)
        {
            await Execute(conn, """
                CREATE TABLE #src(id INT IDENTITY(50,5), v INT);
                CREATE TABLE #dest(id INT IDENTITY(10,3), v INT);
                CREATE TABLE #plain(v INT);
                """);
            var events = new List<(string,int?,int?)>();
            foreach (var sql in new[] {
                "INSERT #src(v) VALUES(1)",
                "INSERT #plain VALUES(1)",
                "INSERT #src(v) OUTPUT inserted.id INTO #dest(v) VALUES(2),(3)",
                "INSERT #src(v) OUTPUT inserted.id INTO #dest(v) SELECT 1 WHERE 1=0",
                "UPDATE #src SET v=5 OUTPUT inserted.id INTO #dest(v) WHERE id=50",
                "SET IDENTITY_INSERT #src ON",
                "INSERT #src(id,v) OUTPUT inserted.id INTO #dest(v) VALUES(88,4)",
                "INSERT #src(id,v) OUTPUT inserted.id INTO #plain VALUES(92,5)",
                "SET IDENTITY_INSERT #src OFF",
                "INSERT #plain OUTPUT inserted.v INTO #dest(v) VALUES(8)",
                "INSERT #src(v) VALUES(6)",
                "INSERT #plain SELECT 1 WHERE 1=0"
            })
            {
                await Execute(conn, sql);
                await using var cmd = new SqlCommand(
                    "SELECT CAST(SCOPE_IDENTITY() AS INT), CAST(@@IDENTITY AS INT)", conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                Assert.True(await reader.ReadAsync());
                events.Add((sql, reader.IsDBNull(0) ? null : reader.GetInt32(0),
                    reader.IsDBNull(1) ? null : reader.GetInt32(1)));
            }
            return events;
        }
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        var expected = await Run(reference);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await Run(local);
        for (int i=0; i<expected.Count; i++)
            log.WriteLine($"SQL Server {expected[i]} PocketTSQL {actual[i]}");
        Assert.Equal(expected,actual);
    }
}
