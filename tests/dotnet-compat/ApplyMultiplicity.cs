using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task<(string Metadata, string Rows)> ReadApplyRows(SqlConnection conn, string sql)
    {
        await using var cmd = new SqlCommand(sql, conn);
        await using var reader = await cmd.ExecuteReaderAsync();
        var metadata = JsonSerializer.Serialize(reader.GetColumnSchema().Select(c =>
            new { c.ColumnName, c.DataTypeName, c.NumericPrecision, c.NumericScale, c.ColumnSize, c.AllowDBNull }));
        var rows = new List<object?[]>();
        while (await reader.ReadAsync())
            rows.Add(Enumerable.Range(0, reader.FieldCount).Select(i => Cell(reader, i)).ToArray());
        Assert.False(await reader.NextResultAsync(), sql);
        return (metadata, JsonSerializer.Serialize(rows));
    }

    [Theory]
    [InlineData(239)]
    [InlineData(617)]
    [InlineData(1907)]
    public async Task ApplyMultiplicity(int seed)
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        foreach (var expr in new[] { "d.k", "k+1", "(SELECT d.k)" })
        {
            foreach (var invalid in new[] {
                $"SELECT TOP ({expr}) d.k FROM (VALUES (1),(2)) d(k)",
                $"SELECT d.k FROM (VALUES (1),(2)) d(k) ORDER BY d.k OFFSET ({expr}) ROWS",
                $"SELECT d.k FROM (VALUES (1),(2)) d(k) ORDER BY d.k OFFSET 0 ROWS FETCH NEXT ({expr}) ROWS ONLY"
            })
            {
                if (reference != null)
                    Assert.Equal("error 4115 15 1", await ScalarSnapshot(reference, invalid));
                Assert.Equal("error 4115 15 1", await ScalarSnapshot(local, invalid));
            }
        }
        var rng = new Random(seed);
        const string parents = "(VALUES (1,1),(2,1),(3,2),(4,3),(5,4)) p(id,k)";
        var children = "(VALUES " + string.Join(",", Enumerable.Range(1,16)
            .Select(i => $"({i},{rng.Next(1,4)},{(i % 4 == 0 ? "NULL" : rng.Next(-2,3).ToString())})")) + ") c(id,k,n)";
        foreach (var limit in new[] { "0", "1", "2", "5", "20", "p.id", "page" })
        foreach (var outer in new[] { false, true })
        foreach (var direction in new[] { "ASC", "DESC" })
        foreach (var ties in new[] { false, true })
        foreach (var distinct in new[] { false, true })
        {
            var keep = ties ? "WITH TIES " : "";
            var rank = ties ? "RANK" : "ROW_NUMBER";
            var unique = distinct ? "DISTINCT " : "";
            var apply = outer ? "OUTER" : "CROSS";
            var join = outer ? "LEFT" : "INNER";
            bool page = limit == "page";
            if (page && ties) continue;
            var top = page ? "" : $"TOP ({limit}) {keep}";
            var afterSort = page ? " OFFSET (p.id-1) ROWS FETCH NEXT p.id ROWS ONLY" : "";
            var bounds = page ? "a.rn>=p.id AND a.rn<2*p.id" : $"a.rn<={limit}";
            var sql = $"SELECT p.id,a.n FROM {parents} {apply} APPLY " +
                $"(SELECT {unique}{top}c.n FROM {children} WHERE c.k=p.k ORDER BY c.n {direction}{afterSort}) a " +
                "ORDER BY p.id,a.n";
            var control = $"SELECT p.id,a.n FROM {parents} {join} JOIN " +
                $"(SELECT u.k,u.n,{rank}() OVER (PARTITION BY u.k ORDER BY u.n {direction}) AS rn " +
                $"FROM (SELECT {unique}c.k,c.n FROM {children}) u) a ON a.k=p.k AND {bounds} ORDER BY p.id,a.n";
            try
            {
                var actual = await ReadApplyRows(local, sql);
                var ranked = await ReadApplyRows(local, control);
                if (reference != null)
                {
                    Assert.Equal(await ReadApplyRows(reference, sql), actual);
                    Assert.Equal(await ReadApplyRows(reference, control), ranked);
                }
                Assert.Equal(ranked.Rows, actual.Rows);
            }
            catch (Exception ex)
            {
                throw new Xunit.Sdk.XunitException($"seed={seed} {sql}\n{control}\n{ex}");
            }
        }
    }

    [Fact]
    public async Task SetPagination()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        const string union = "SELECT 1 AS a UNION ALL SELECT 2 AS b";
        foreach (var (query, rows) in new[] {
            ($"{union} ORDER BY a OFFSET 1 ROWS", "[[2]]"),
            ($"SELECT * FROM ({union} ORDER BY b OFFSET 1 ROWS) s", "[[1]]"),
            ($"SELECT a FROM ({union}) s ORDER BY a OFFSET 1 ROWS", "[[2]]"),
            ($"WITH s AS ({union} ORDER BY b OFFSET 1 ROWS) SELECT a FROM s", "[[1]]"),
            ($"SELECT ({union} ORDER BY b OFFSET 1 ROWS) AS v", "[[1]]"),
            ("SELECT * FROM (SELECT 1 AS a ORDER BY a OFFSET 1 ROWS UNION ALL SELECT 2 AS b) s", "[[2]]")
        })
        {
            var actual = await ReadApplyRows(local, query);
            if (reference != null) Assert.Equal(await ReadApplyRows(reference, query), actual);
            Assert.Equal(rows, actual.Rows);
        }
        foreach (var (query, error) in new[] {
            ($"SELECT * FROM ({union} ORDER BY a OFFSET 1 ROWS) d", "error 207 16 1"),
            ($"SELECT * FROM ({union} ORDER BY b) d", "error 1033 15 1")
        })
        {
            if (reference != null) Assert.Equal(error, await ScalarSnapshot(reference, query));
            Assert.Equal(error, await ScalarSnapshot(local, query));
        }
        foreach (var op in new[] { "UNION ALL", "UNION", "INTERSECT", "EXCEPT" })
        foreach (var key in new[] { "n", "1", "r.n" })
        foreach (var direction in new[] { "DESC", "ASC" })
        foreach (var lateral in new[] { "CROSS", "OUTER" })
        foreach (var fetch in new[] { "", " FETCH NEXT p.id ROWS ONLY" })
        {
            const string left = "SELECT l.n FROM (VALUES (1),(1),(NULL),(3),(5)) l(n)";
            const string right = "SELECT r.n FROM (VALUES (2),(3),(NULL),(5)) r(n)";
            var page = $"{left} {op} {right} ORDER BY {key} {direction} OFFSET (p.id-1) ROWS{fetch}";
            var bounds = "t.rn >= p.id" + (fetch == "" ? "" : " AND t.rn < 2*p.id");
            var ranked = $"{left} {op} SELECT t.n FROM (SELECT s.n, ROW_NUMBER() OVER (ORDER BY s.n {direction}) rn " +
                         $"FROM ({right}) s) t WHERE {bounds}";
            string Wrap(string inner) => $"SELECT p.id,x.n FROM (VALUES (1),(2),(4),(9)) p(id) {lateral} APPLY ({inner}) x ORDER BY p.id,x.n";
            var sql = Wrap(page);
            var control = Wrap(ranked);
            try
            {
                var expected = reference == null ? default : await ReadApplyRows(reference, sql);
                var actual = await ReadApplyRows(local, sql);
                var alternative = await ReadApplyRows(local, control);
                if (reference != null)
                {
                    Assert.True(expected == actual, $"expected {expected} actual {actual}");
                    var comparison = await ReadApplyRows(reference, control);
                    Assert.True(comparison == alternative, $"control {comparison} alternative {alternative}");
                }
                Assert.Equal(alternative.Rows, actual.Rows);
            }
            catch (Exception ex)
            {
                throw new Xunit.Sdk.XunitException($"{sql}\n{control}\n{ex}");
            }
        }
    }
}
