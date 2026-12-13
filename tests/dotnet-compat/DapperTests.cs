using Dapper;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

[Collection("PocketTSQL")]
public sealed class DapperTests(PocketTSQLServerFixture fx)
{
    public sealed record Author(int Id, string Name);
    public sealed record Book(int Id, string Title, int AuthorId, decimal Price);

    [Fact]
    public async Task Dapper_Crud_Join_QueryMultiple_Merge_OpenJson_Work()
    {
        await using var conn = new SqlConnection(fx.ConnectionString());
        await conn.OpenAsync();

        await conn.ExecuteAsync("""
            IF OBJECT_ID(N'dbo.DapperBooks', N'U') IS NOT NULL DROP TABLE dbo.DapperBooks;
            IF OBJECT_ID(N'dbo.DapperAuthors', N'U') IS NOT NULL DROP TABLE dbo.DapperAuthors;
            CREATE TABLE dbo.DapperAuthors (Id INT PRIMARY KEY, Name NVARCHAR(100) NOT NULL);
            CREATE TABLE dbo.DapperBooks (Id INT IDENTITY(1,1) PRIMARY KEY, Title NVARCHAR(100) NOT NULL, AuthorId INT NOT NULL REFERENCES dbo.DapperAuthors(Id), Price DECIMAL(18,2) NOT NULL);
            INSERT INTO dbo.DapperAuthors (Id, Name) VALUES (1, N'Ada'), (2, N'Grace');
            INSERT INTO dbo.DapperBooks (Title, AuthorId, Price) VALUES (N'Notes', 1, 19.95), (N'Compiler', 2, 29.50);
            """);

        var joined = (await conn.QueryAsync<Book, Author, (Book, Author)>(
            "SELECT b.Id, b.Title, b.AuthorId, b.Price, a.Id, a.Name FROM dbo.DapperBooks b JOIN dbo.DapperAuthors a ON a.Id = b.AuthorId ORDER BY b.Id",
            (b, a) => (b, a),
            splitOn: "Id"
        )).ToList();

        Assert.Equal(2, joined.Count);
        Assert.Equal("Ada", joined[0].Item2.Name);
        Assert.Equal(29.50m, joined[1].Item1.Price);

        using var multi = await conn.QueryMultipleAsync("""
            SELECT COUNT(*) FROM dbo.DapperAuthors;
            SELECT j.Tag, j.Qty
            FROM (SELECT N'[{"tag":"fast","qty":5}]' AS Doc) x
            CROSS APPLY OPENJSON(x.Doc) WITH (Tag NVARCHAR(20) N'$.tag', Qty INT N'$.qty') j;
            """);
        var authorCnt = await multi.ReadSingleAsync<int>();
        var oj = await multi.ReadSingleAsync<(string Tag, int Qty)>();
        Assert.Equal(2, authorCnt);
        Assert.Equal("fast", oj.Tag);
        Assert.Equal(5, oj.Qty);

        var mergeActions = (await conn.QueryAsync<string>("""
            MERGE INTO dbo.DapperAuthors AS t
            USING (VALUES (1, N'Ada Lovelace'), (3, N'Alan')) AS s(Id, Name)
            ON t.Id = s.Id
            WHEN MATCHED THEN UPDATE SET t.Name = s.Name
            WHEN NOT MATCHED THEN INSERT (Id, Name) VALUES (s.Id, s.Name)
            OUTPUT $action;
            """)).ToList();
        Assert.Contains("UPDATE", mergeActions);
        Assert.Contains("INSERT", mergeActions);

        var tz = await conn.QuerySingleAsync<string>(
            "SELECT CAST(CAST('2026-06-15 12:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Turkey Standard Time' AS NVARCHAR(40));");
        Assert.Contains("+03:00", tz);

        var propOk = await conn.QuerySingleAsync<int>(
            "SELECT OBJECTPROPERTY(OBJECT_ID(N'dbo.DapperAuthors'), 'IsUserTable');");
        Assert.Equal(1, propOk);

        var trEq = await conn.QuerySingleAsync<int>(
            "SELECT CASE WHEN N'istanbul' COLLATE Turkish_CI_AS = N'İSTANBUL' COLLATE Turkish_CI_AS THEN 1 ELSE 0 END;");
        Assert.Equal(1, trEq);
    }
}
