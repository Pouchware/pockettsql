using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task UnicodeWordOrder()
    {
        async Task<List<string>> Run(SqlConnection conn)
        {
            await Execute(conn, """
                CREATE TABLE #words(id int PRIMARY KEY,
                    u nvarchar(16) COLLATE SQL_Latin1_General_CP1_CI_AS,
                    a varchar(16) COLLATE SQL_Latin1_General_CP1_CI_AS);
                INSERT #words(id,u) VALUES (1,N'1'),(2,N'-1'),(3,N'10'),(4,N'-10'),
                    (5,N'1-0'),(6,N'10-'),(7,N'1''0'),(8,N'2'),(9,N'ab'),(10,N'a-b'),
                    (11,N'a''b'),(12,N'-ab'),(13,N'ab-'),(14,N'a--b'),(15,N'AB '),(16,NULL);
                UPDATE #words SET a=u;
                """);
            var events = new List<string>();
            foreach (bool indexed in new[] {false,true})
            {
                if (indexed) await Execute(conn,"CREATE INDEX ix_words ON #words(u,id)");
                foreach (string query in new[] {
                    "SELECT id FROM #words ORDER BY u,id",
                    "SELECT MIN(u),MAX(u) FROM #words WHERE id<=8",
                    "SELECT id FROM #words WHERE u>'1' AND u<'2' ORDER BY id",
                    "SELECT id FROM #words ORDER BY a,id",
                    "SELECT id FROM #words ORDER BY u COLLATE Latin1_General_BIN2,id",
                    "SELECT id FROM #words WHERE u>N'1' AND u<N'2' ORDER BY id",
                    "SELECT id FROM #words WHERE u BETWEEN N'1' AND N'2' ORDER BY id",
                    "SELECT id FROM #words WHERE u=N'ab' ORDER BY id",
                    "SELECT id,ROW_NUMBER() OVER(ORDER BY u,id) FROM #words ORDER BY id",
                    "SELECT u,id FROM #words ORDER BY 1,2"
                })
                {
                    await using var cmd = new SqlCommand(query,conn);
                    await using var reader = await cmd.ExecuteReaderAsync();
                    var rows = new List<object?[]>();
                    while (await reader.ReadAsync())
                        rows.Add(Enumerable.Range(0, reader.FieldCount).Select(i => Cell(reader,i)).ToArray());
                    events.Add(System.Text.Json.JsonSerializer.Serialize(new {indexed,query,rows}));
                }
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
            if (expected[i]!=actual[i]) log.WriteLine($"reference {expected[i]} local {actual[i]}");
        Assert.Equal(expected,actual);
    }
}
