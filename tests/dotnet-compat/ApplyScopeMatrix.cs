using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task ApplyScopeMatrix()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        static string ReadInt(string snapshot)
        {
            using var doc = System.Text.Json.JsonDocument.Parse(snapshot);
            return doc.RootElement.GetProperty("Value").GetRawText();
        }
        var failures = new List<string>();
        foreach (var outer in new[] { "", "d", "f" })
        foreach (var join in new[] { "CROSS", "OUTER" })
        foreach (var alias in new[] { "d", "e" })
        foreach (var col in new[] { "k", "z" })
        foreach (var lookup in new[] { "k", "d.k", "e.k", "d.z" })
        foreach (var depth in Enumerable.Range(0, 4))
        {
            var expr = lookup;
            for (int i = 0; i < depth; i++) expr = $"(SELECT {expr})";
            var inner = $"SELECT {expr} AS n FROM (SELECT 17 AS {col}) {alias}";
            var sql = $"SELECT a.n AS v FROM (SELECT 29 AS k) d {join} APPLY ({inner}) a";
            var control = $"SELECT ({inner}) AS v FROM (SELECT 29 AS k) d";
            if (outer.Length > 0)
            {
                sql = $"SELECT ({sql}) AS v FROM (SELECT 41 AS k) {outer}";
                control = $"SELECT ({control}) AS v FROM (SELECT 41 AS k) {outer}";
            }
            var actual = await ScalarSnapshot(local, sql);
            var scalar = await ScalarSnapshot(local, control);
            var expected = reference == null ? actual : await ScalarSnapshot(reference, sql);
            var expectedScalar = reference == null ? scalar : await ScalarSnapshot(reference, control);
            // Singleton scalar subqueries may be nullable even for non-null columns.
            var diff = Difference(actual, scalar);
            // Distinct sentinels make the chosen scope observable even when
            // both projections share a binder and there is no live reference.
            var contract = lookup switch {
                "k" => col == "k" ? "17" : "29",
                "d.k" when alias != "d" => "29",
                "e.k" when alias != "e" => "error 4104 16 1",
                "d.z" when alias != "d" => "error 207 16 1",
                _ => lookup.EndsWith("." + col) ? "17" : "error 207 16 1"
            };
            var observed = actual.StartsWith("error ") ? actual : ReadInt(actual);
            if (actual != expected || scalar != expectedScalar || (diff != "" && diff != "AllowDBNull") ||
                observed != contract)
                failures.Add($"{sql}\napply {actual} vs {expected}\nscalar {scalar} vs {expectedScalar}");
        }
        foreach (var (sql, valid) in new[] {
            ("SELECT x.n AS v FROM (SELECT N'[29]' AS doc) d CROSS APPLY OPENJSON(d.doc) WITH (n int '$') x", true),
            ("SELECT x.n AS v FROM (SELECT N'[29]' AS doc) d OUTER APPLY OPENJSON(d.doc) WITH (n int '$') x", true),
            ("SELECT x.n AS v FROM (SELECT N'[29]' AS doc) d CROSS JOIN OPENJSON(d.doc) WITH (n int '$') x", false),
            ("SELECT x.n AS v FROM (SELECT 29 AS k) d CROSS JOIN (VALUES(d.k)) x(n)", false),
            ("SELECT x.n AS v FROM (SELECT 29 AS k) d CROSS APPLY (VALUES(d.k)) x(n)", true),
            ("SELECT (SELECT x.n FROM (SELECT 1 AS i) t JOIN (SELECT 29 AS n) x ON x.n=d.k) AS v FROM (SELECT 29 AS k) d", true),
        })
        {
            var actual = await ScalarSnapshot(local, sql);
            var expected = reference == null ? actual : await ScalarSnapshot(reference, sql);
            if (actual != expected || (valid ? actual.StartsWith("error ") || ReadInt(actual) != "29" : actual != "error 4104 16 1"))
                failures.Insert(0, $"{sql}\n{actual} vs {expected}");
        }
        Assert.True(failures.Count == 0, $"{failures.Count} mismatches\n" + string.Join("\n", failures.Take(6)));
    }
}
