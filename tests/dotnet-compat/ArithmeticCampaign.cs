using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task<string> ScalarSnapshot(SqlConnection conn, string sql)
    {
        try { return await ReadScalarSnapshot(conn, sql); }
        catch (SqlException error) { return $"error {error.Number} {error.Class} {error.State}"; }
    }

    private static async Task<string> ReadScalarSnapshot(SqlConnection conn, string sql)
    {
        await using var cmd = new SqlCommand(sql, conn);
        return await CommandSnapshot(cmd);
    }

    private static async Task<string> CommandSnapshot(SqlCommand cmd)
    {
        var sql = cmd.CommandText;
        await using var reader = await cmd.ExecuteReaderAsync();
        var c = Assert.Single(reader.GetColumnSchema());
        Assert.True(await reader.ReadAsync(), sql);
        var snapshot = JsonSerializer.Serialize(new {
            c.ColumnName, c.DataTypeName, c.NumericPrecision, c.NumericScale, c.AllowDBNull,
            Value = Cell(reader, 0)
        });
        Assert.False(await reader.ReadAsync(), sql);
        Assert.False(await reader.NextResultAsync(), sql);
        return snapshot;
    }

    [Fact]
    public async Task ArithmeticCampaign()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);

        var domains = new[] { (38,2), (38,38), (12,6), (35,0), (22,16), (38,0) };
        var failures = new List<string>();
        foreach (var (p,s) in domains)
        foreach (var (q,t) in domains)
        foreach (var op in "+-*/%")
        foreach (var missing in new[] { true, false })
        {
            var x = missing ? "NULL" : s == 0 ? "1" : "0.5";
            var y = missing ? "NULL" : t == 0 ? "1" : "0.5";
            var expr = $"CAST({x} AS decimal({p},{s})) {op} CAST({y} AS decimal({q},{t}))";
            var direct = $"SELECT {expr} AS v";
            var baseline = await ScalarSnapshot(local, direct);
            // SQL Edge also overflows when aligning 1 to scale 38 for remainder.
            var overflow = !missing && ((s == 38 && t == 38 && op == '+') ||
                (op == '%' && Math.Abs(s - t) == 38));
            if (overflow ? baseline != "error 8115 16 2" : baseline.StartsWith("error "))
                failures.Add($"{direct} unexpected outcome {baseline}");
            foreach (var sql in new[] {
                direct,
                $"SELECT v FROM ({direct}) AS d",
                $"WITH d AS ({direct}) SELECT v FROM d"
            })
            {
                var actual = sql == direct ? baseline : await ScalarSnapshot(local, sql);
                var expected = reference == null ? baseline : await ScalarSnapshot(reference, sql);
                if (actual != expected || actual != baseline)
                    failures.Add($"{sql}\nexpected {expected}\ndirect {baseline}\nactual {actual}");
            }
        }
        Assert.True(failures.Count == 0, $"{failures.Count} mismatches\n" + string.Join("\n", failures.Take(5)));
    }

    private async Task OpenArithmeticReference(SqlConnection? reference)
    {
        if (reference != null)
        {
            await reference.OpenAsync();
            if (Environment.GetEnvironmentVariable("POCKET_ARITHMETIC_EDGE") == "1")
            {
                Assert.NotEqual("1", Environment.GetEnvironmentVariable("MSSQL_ORACLE_REQUIRED"));
                await using var edition = new SqlCommand("SELECT @@VERSION", reference);
                Assert.Contains("Azure SQL Edge", (string)(await edition.ExecuteScalarAsync())!);
                log.WriteLine("Exploratory SQL Edge comparison only.");
            }
            else await VerifyReference(reference);
        }
    }

    private sealed record ArithmeticNode(string Token, ArithmeticNode? Left = null, ArithmeticNode? Right = null)
    {
        public string Sql => Left == null ? Token : $"({Left.Sql} {Token} {Right!.Sql})";

        public IEnumerable<ArithmeticNode> Reductions()
        {
            if (Left == null || Right == null) yield break;
            yield return Left;
            yield return Right;
            foreach (var x in Left.Reductions()) yield return this with { Left = x };
            foreach (var y in Right.Reductions()) yield return this with { Right = y };
        }

        public static ArithmeticNode Generate(Random rng, int depth)
        {
            if (depth > 0)
                return new("+-*/%"[rng.Next(5)].ToString(),
                    Generate(rng, depth - 1), Generate(rng, rng.Next(depth)));
            int p = rng.Next(2, 39), s = rng.Next(p);
            string value = new[] { "0.125", "-1.75", "3", "7.005", "-0.5", "2.51" }[rng.Next(6)];
            return new($"CAST({value} AS decimal({p},{s}))");
        }
    }

    private static string Difference(string expected, string actual)
    {
        if (expected == actual) return "";
        if (expected.StartsWith("error ") || actual.StartsWith("error "))
            return (expected.StartsWith("error ") ? expected : "row") + " -> " +
                (actual.StartsWith("error ") ? actual : "row");
        using var a = JsonDocument.Parse(expected);
        using var b = JsonDocument.Parse(actual);
        return string.Join(",", a.RootElement.EnumerateObject()
            .Where(x => x.Value.GetRawText() != b.RootElement.GetProperty(x.Name).GetRawText())
            .Select(x => x.Name));
    }

    [Theory]
    [InlineData(1729)]
    [InlineData(65537)]
    [InlineData(314159)]
    public async Task NestedArithmeticCampaign(int seed)
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);

        async Task<(string Key, string Detail)> Compare(ArithmeticNode node)
        {
            var sql = $"SELECT {node.Sql} AS v";
            var direct = await ScalarSnapshot(local, sql);
            var cte = $"WITH d AS ({sql}) SELECT v FROM d";
            var wrapped = await ScalarSnapshot(local, cte);
            if (direct != wrapped)
                return ("cte " + Difference(direct, wrapped), $"{sql}\n{direct}\n{wrapped}");
            if (reference != null)
            {
                var expected = await ScalarSnapshot(reference, sql);
                var projected = await ScalarSnapshot(reference, cte);
                if (expected != projected)
                    return ("reference cte " + Difference(expected, projected), $"{cte}\n{expected}\n{projected}");
                if (expected != direct)
                    return ("oracle " + Difference(expected, direct), $"{sql}\n{expected}\n{direct}");
            }
            else if (direct.StartsWith("error ") && !direct.StartsWith("error 8115 ") &&
                     !direct.StartsWith("error 8134 "))
                return (direct, sql);
            return ("", "");
        }

        var repetitions = Environment.GetEnvironmentVariable("POCKET_ARITHMETIC_CASES") is string raw
            ? int.Parse(raw) : 100;
        Assert.InRange(repetitions, 100, 100000);
        var rng = new Random(seed);
        var groups = new Dictionary<string, (int Count, string Example)>();
        for (int i = 0; i < repetitions; i++)
        {
            var node = ArithmeticNode.Generate(rng, rng.Next(2, 5));
            var (key, detail) = await Compare(node);
            if (key == "") continue;
            if (groups.TryGetValue(key, out var group))
            {
                groups[key] = (group.Count + 1, group.Example);
                continue;
            }
            while (true)
            {
                var before = node;
                foreach (var smaller in node.Reductions())
                {
                    var candidate = await Compare(smaller);
                    if (candidate.Key != key) continue;
                    node = smaller;
                    detail = candidate.Detail;
                    break;
                }
                if (node == before) break;
            }
            groups[key] = (1, $"seed={seed} index={i} {key} {detail}");
        }
        Assert.True(groups.Count == 0, string.Join("\n", groups.Values.Select(g => $"{g.Count}x {g.Example}")));
    }

    [Fact]
    public async Task MixedArithmetic()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        var failures = new List<string>();
        foreach (var type in new[] { System.Data.SqlDbType.Int, System.Data.SqlDbType.BigInt,
                                    System.Data.SqlDbType.SmallInt, System.Data.SqlDbType.TinyInt,
                                    System.Data.SqlDbType.Real, System.Data.SqlDbType.Float })
        foreach (var op in "+-*/%")
        foreach (bool reverse in new[] { false, true })
        {
            bool approximate = type is System.Data.SqlDbType.Real or System.Data.SqlDbType.Float;
            string Query(string a, string b) => reverse ? $"SELECT {b} {op} {a} AS v" : $"SELECT {a} {op} {b} AS v";
            var sql = Query("@a", "@b");
            SqlCommand Build(SqlConnection conn)
            {
                var cmd = new SqlCommand(sql, conn);
                var a = cmd.Parameters.Add("@a", System.Data.SqlDbType.Decimal);
                a.Precision = 18;
                a.Scale = 4;
                cmd.Parameters.Add("@b", type);
                return cmd;
            }
            await using var cmd = Build(local);
            await using var oracle = reference == null ? null : Build(reference);
            foreach (bool prepared in new[] { false, true })
            {
                if (prepared)
                {
                    cmd.Prepare();
                    oracle?.Prepare();
                }
                int execution = 0;
                foreach (var (x,y) in new[] { (1.25m, 3), (-12.5m, 7), (1234567890.1234m, 239) })
                {
                    var literal = Query($"CAST({x.ToString(System.Globalization.CultureInfo.InvariantCulture)} AS decimal(18,4))", $"CAST({y} AS {type})");
                    async Task<string> RunCommand(SqlCommand c)
                    {
                        c.Parameters[0].Value = x;
                        c.Parameters[1].Value = y;
                        try { return await CommandSnapshot(c); }
                        catch (SqlException e) { return string.Join(" / ", e.Errors.Cast<SqlError>().Select(err => $"error {err.Number} {err.Class} {err.State}")); }
                    }
                    var baseline = await ScalarSnapshot(local, literal);
                    var actual = await RunCommand(cmd);
                    var expected = reference == null ? baseline : await ScalarSnapshot(reference, literal);
                    var invalid = approximate && op == '%';
                    var contract = invalid && prepared
                        ? execution == 0 ? "error 402 16 1 / error 8180 16 1" : "error 8179 16 1"
                        : expected;
                    execution++;
                    var rpc = oracle == null ? contract : await RunCommand(oracle);
                    if (actual != rpc || baseline != expected || rpc != contract ||
                        (invalid ? baseline != "error 402 16 1" : baseline.StartsWith("error ")))
                        failures.Add($"{literal} prepared={prepared}\nexpected {expected}\nreference RPC {rpc}\nlocal {baseline}\nlocal RPC {actual}");
                }
            }
        }
        Assert.True(failures.Count == 0, $"{failures.Count} mismatches\n" + string.Join("\n", failures.Take(6)));
    }

    [Fact]
    public async Task PrepareDiagnostics()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        var failures = new List<string>();
        foreach (var (sql, code) in new[] {
            ("SELECT @x + missing_column", 207),
            ("SELECT @x + (SELECT k) FROM (SELECT 1 AS k) d CROSS JOIN (SELECT 2 AS k) e", 209),
            ("SELECT @x FROM MissingArithmeticSource", 208),
            ("SELECT @x + missing_alias.k", 4104),
            ("SELECT @x + d.k FROM (SELECT 1 AS v) d", 207),
            ("SELECT @x + (SELECT d.k FROM (SELECT 1 AS v) d) FROM (SELECT 2 AS k) d", 207),
            ("SELECT @x + (SELECT (SELECT d.k) FROM (SELECT 1 AS v) d) FROM (SELECT 2 AS k) d", 207),
            ("SELECT @x % CAST(3 AS FLOAT)", 402),
        })
        {
            async Task<string> Observe(SqlConnection conn)
            {
                await using var cmd = new SqlCommand(sql, conn);
                cmd.Parameters.Add("@x", System.Data.SqlDbType.Int).Value = 1;
                cmd.Prepare();
                var events = new List<string>();
                for (int i = 0; i < 2; i++)
                {
                    try { events.Add(await CommandSnapshot(cmd)); }
                    catch (SqlException e)
                    {
                        events.Add(string.Join(",", e.Errors.Cast<SqlError>().Select(x => x.Number)));
                    }
                }
                return string.Join("/", events);
            }
            var actual = await Observe(local);
            var expected = reference == null ? $"{code},8180/8179" : await Observe(reference);
            if (actual != expected) failures.Add($"{sql} expected {expected} actual {actual}");
        }
        Assert.True(failures.Count == 0, string.Join("\n", failures));
    }
}
