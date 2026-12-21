using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task StoredSetCampaign()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        if (reference != null) await Execute(reference, "USE tempdb");
        var suffix = Guid.NewGuid().ToString("N");
        var view = $"dbo.PageView_{suffix}";
        var function = $"dbo.PageFn_{suffix}";
        var target = $"dbo.PageRows_{suffix}";

        async Task<List<string>> Observe(SqlConnection conn)
        {
            var events = new List<string>();
            await Execute(conn, $"CREATE TABLE {target}(n int NULL)");
            try
            {
                foreach (var op in new[] { "UNION ALL", "UNION", "INTERSECT", "EXCEPT" })
                {
                    var body = $"SELECT l.a FROM (VALUES (1),(NULL),(3)) l(a) {op} " +
                               "SELECT r.b FROM (VALUES (1),(2),(NULL),(4)) r(b)";
                    string Page(string name) => $"{body} ORDER BY {name} OFFSET 1 ROWS FETCH NEXT 2 ROWS ONLY";
                    await Execute(conn, $"CREATE VIEW {view} AS {Page("b")}");
                    await Execute(conn, $"CREATE FUNCTION {function}() RETURNS TABLE AS RETURN ({Page("b")})");
                    var fromView = await ReadApplyRows(conn, $"SELECT a FROM {view} ORDER BY a");
                    var fromFunction = await ReadApplyRows(conn, $"SELECT a FROM {function}() ORDER BY a");
                    Assert.Equal(fromView, fromFunction);
                    var branch = await ReadApplyRows(conn,
                        $"SELECT a FROM (SELECT l.a FROM (VALUES (1),(NULL),(3)) l(a) {op} SELECT b FROM (VALUES (1),(2)) r(b)) s ORDER BY a");
                    Assert.Equal(branch.Rows, fromView.Rows);
                    var page = await ReadApplyRows(conn,
                        $"SELECT a FROM (SELECT a,ROW_NUMBER() OVER (ORDER BY a) rn FROM ({body}) s) t WHERE rn BETWEEN 2 AND 3 ORDER BY a");
                    events.Add(fromView.Metadata);
                    events.Add(fromView.Rows);
                    foreach (var source in new[] { Page("a"), $"SELECT a FROM {view}", $"SELECT a FROM {function}()" })
                    {
                        await Execute(conn, "BEGIN TRANSACTION");
                        var count = await Execute(conn, $"INSERT INTO {target}(n) {source}");
                        var rows = await ReadApplyRows(conn, $"SELECT n FROM {target} ORDER BY n");
                        events.Add($"{op} {count} {rows.Rows}");
                        Assert.Equal(source == Page("a") ? page.Rows : fromView.Rows, rows.Rows);
                        using var inserted = System.Text.Json.JsonDocument.Parse(rows.Rows);
                        Assert.Equal(inserted.RootElement.GetArrayLength(), count);
                        await Execute(conn, "ROLLBACK TRANSACTION");
                        Assert.Equal("[]", (await ReadApplyRows(conn, $"SELECT n FROM {target}")).Rows);
                    }
                    // The same query text must not reuse the previous view body
                    // across ALTER, even after a transactional schema rollback.
                    var readView = $"SELECT a FROM {view} ORDER BY a";
                    await Execute(conn, "BEGIN TRANSACTION");
                    await Execute(conn, $"ALTER VIEW {view} AS SELECT 99 AS a");
                    Assert.Equal("[[99]]", (await ReadApplyRows(conn, readView)).Rows);
                    await Execute(conn, "ROLLBACK TRANSACTION");
                    Assert.Equal(fromView, await ReadApplyRows(conn, readView));
                    await Execute(conn, $"DROP FUNCTION {function}");
                    await Execute(conn, $"DROP VIEW {view}");
                }
            }
            finally
            {
                await Execute(conn, "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION");
                await Execute(conn, $"DROP FUNCTION IF EXISTS {function}");
                await Execute(conn, $"DROP VIEW IF EXISTS {view}");
                await Execute(conn, $"DROP TABLE IF EXISTS {target}");
            }
            return events;
        }

        var expected = reference == null ? null : await Observe(reference);
        var actual = await Observe(local);
        if (expected != null) Assert.Equal(expected, actual);
    }

    [Fact]
    public async Task InvalidModuleReplacement()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        if (reference != null) await Execute(reference, "USE tempdb");
        var name = "dbo.ValidFn_" + Guid.NewGuid().ToString("N");
        foreach (var conn in new[] { reference, local })
        {
            if (conn == null) continue;
            await Execute(conn, $"CREATE FUNCTION {name}(@x int) RETURNS TABLE AS RETURN (SELECT @x AS n)");
            try
            {
                var read = $"SELECT n FROM {name}(37)";
                var original = await ReadApplyRows(conn, read);
                Assert.Equal("[[37]]", original.Rows);
                foreach (var (query, code) in new[] {
                    ("SELECT @x AS a UNION ALL SELECT 2 AS b ORDER BY a OFFSET 1 ROWS", 207),
                    ("SELECT @x + 1", 4514),
                    ("SELECT @x AS n, 2 AS n", 4506),
                    ("SELECT @absent AS n", 137),
                    ("SELECT * FROM Missing_" + Guid.NewGuid().ToString("N"), 208),
                })
                {
                    var sql = $"ALTER FUNCTION {name}(@x int) RETURNS TABLE AS RETURN ({query})";
                    var error = await Assert.ThrowsAsync<SqlException>(() => Execute(conn, sql));
                    Assert.Equal(code, error.Number);
                    Assert.Equal(original, await ReadApplyRows(conn, read));
                }
            }
            finally { await Execute(conn, $"DROP FUNCTION IF EXISTS {name}"); }
        }
    }
}
