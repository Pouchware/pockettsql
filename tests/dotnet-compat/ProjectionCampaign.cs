using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private record ProjectionStep(string Alias, int Min, bool Wildcard);
    private record ProjectionResult(string Schema, string Values, int? Error = null, string? Name = null, bool? Nullable = null);

    // A flattened physical scan must see the same ordered set of keys as
    // the nested projections. Each layer can be deleted independently.
    [Theory]
    [InlineData(7817)]
    [InlineData(11213)]
    [InlineData(31627)]
    public async Task ProjectionCampaign(int seed)
    {
        var random = new Random(seed);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        if (reference != null)
        {
            await reference.OpenAsync();
            await VerifyReference(reference);
        }
        var db = "Projection_" + Guid.NewGuid().ToString("N");
        const string table = "ProjectionSource";
        var create = $"CREATE TABLE {table}(k INT NOT NULL, hidden INT NOT NULL)";
        var insert = $"INSERT {table} VALUES " + string.Join(",", Enumerable.Range(1,9).Select(k => $"({k},{10*k})"));
        var installed = new List<SqlConnection>();
        try
        {
            foreach (var conn in new[] { local, reference })
            {
                if (conn == null) continue;
                await Execute(conn, $"CREATE DATABASE [{db}]");
                installed.Add(conn);
                await Execute(conn, $"USE [{db}]");
                await Execute(conn, create);
                await Execute(conn, insert);
            }
            foreach (var conn in installed)
                await Execute(conn, $"CREATE VIEW Projected(a,b) AS SELECT k AS z,hidden AS z FROM {table}");
            foreach (var (definition, code) in new[] {
                ("Projected AS SELECT k AS z,hidden AS z", 4506),
                ("Projected(a,a) AS SELECT k,hidden", 8156),
                ("Projected AS SELECT k+1", 4511),
                ("Projected(a,b) AS SELECT k", 8159)
            })
            {
                var sql = $"CREATE OR ALTER VIEW {definition} FROM {table}";
                const string check = "SELECT b FROM Projected ORDER BY a";
                var err = await Assert.ThrowsAsync<SqlException>(() => Execute(local, sql));
                Assert.Equal(code, err.Number);
                var preserved = await ReadProjection(local, check);
                Assert.Equal("10,20,30,40,50,60,70,80,90", preserved.Values);
                if (reference != null)
                {
                    var expected = await Assert.ThrowsAsync<SqlException>(() => Execute(reference, sql));
                    Assert.Equal((expected.Number, expected.Class, expected.State), (err.Number, err.Class, err.State));
                    Assert.Equal(await ReadProjection(reference, check), preserved);
                }
            }
            foreach (var (source, code) in new[] {
                ($"{table} a CROSS JOIN {table} a", 1011),
                ($"{table}, {table} AS {table}", 1012),
                ($"{table} CROSS JOIN {table}", 1013)
            })
            {
                var sql = $"SELECT * FROM {source}";
                var error = await ReadProjection(local, sql);
                Assert.Equal(code, error.Error);
                if (reference != null) Assert.Equal(await ReadProjection(reference, sql), error);
            }
            foreach (var (body, code) in new[] {
                ($"(SELECT k+1 FROM {table}) d", 8155),
                ($"(SELECT k AS z, hidden AS z FROM {table}) d", 8156),
                ($"(SELECT k,hidden FROM {table}) d(a)", 8158),
                ($"(SELECT k FROM {table}) d(a,b)", 8159),
                ("(VALUES(1,2)) d(a,a)", 8156)
            })
            {
                var sql = $"SELECT * FROM {body}";
                var error = await ReadProjection(local, sql);
                Assert.Equal(code, error.Error);
                if (reference != null) Assert.Equal(await ReadProjection(reference, sql), error);
            }
            foreach (var sql in new[] {
                $"SELECT d.b FROM (SELECT k AS z,hidden AS z FROM {table}) d(a,b) ORDER BY d.a",
                $"WITH d(a,b) AS (SELECT k AS z,hidden AS z FROM {table}) SELECT b FROM d ORDER BY a",
                $"SELECT d.b FROM {table} p CROSS APPLY (SELECT p.k AS z,p.hidden AS z) d(a,b) ORDER BY p.k"
            })
            {
                var output = await ReadProjection(local, sql);
                Assert.Equal("10,20,30,40,50,60,70,80,90", output.Values);
                Assert.Equal("b", output.Name);
                if (reference != null) Assert.Equal(await ReadProjection(reference, sql), output);
            }
            string ambiguous = $"SELECT d.k FROM (SELECT k FROM {table}) d JOIN {table} b ON d.k=b.k WHERE k=1";
            string owned = $"SELECT d.k FROM (SELECT a.* FROM {table} a JOIN {table} b ON a.k=b.k) d WHERE d.k=1";
            var rejected = await ReadProjection(local, ambiguous);
            var accepted = await ReadProjection(local, owned);
            Assert.Equal(209, rejected.Error);
            Assert.Equal("1", accepted.Values);
            if (reference != null)
            {
                Assert.Equal(await ReadProjection(reference, ambiguous), rejected);
                Assert.Equal(await ReadProjection(reference, owned), accepted);
            }
            string[] names = ["k", "hidden", "other", "rank", "a.b"];
            for (int trial = 0; trial < 32; trial++)
            {
                var steps = Enumerable.Range(0, random.Next(1,6)).Select(i =>
                    new ProjectionStep(names[random.Next(names.Length)], random.Next(1,12),
                        i > 0 && random.Next(3) == 0)).ToList();
                bool hidden = trial % 4 == 0;
                bool star = random.Next(2) == 0;
                string Query(List<ProjectionStep> path, bool join)
                {
                    var source = table;
                    var name = "k";
                    for (int i = 0; i < path.Count; i++)
                    {
                        var layer = path[i];
                        var expr = i > 0 && layer.Wildcard ? "q.*" : $"q.[{name}] AS [{layer.Alias}]";
                        var condition = i == 0 ? $"q.hidden >= {10 * layer.Min}" : $"q.[{name}] >= {layer.Min}";
                        source = $"(SELECT {expr} FROM {source} q WHERE {condition})";
                        if (i == 0 || !layer.Wildcard) name = layer.Alias;
                    }
                    string absent = name == "hidden" ? "k" : "hidden";
                    var output = hidden ? $"q.[{absent}]" : star ? "q.*" : $"q.[{name}]";
                    var suffix = join ? $" JOIN {table} outerKeys ON q.[{name}]=outerKeys.k" : "";
                    return $"SELECT {output} FROM {source} q{suffix} ORDER BY q.[{name}]";
                }

                async Task<string?> Difference(List<ProjectionStep> path, bool join)
                {
                    string sql = Query(path, join);
                    var actual = await ReadProjection(local, sql);
                    if (reference != null)
                    {
                        var expected = await ReadProjection(reference, sql);
                        if (expected != actual) return $"SQL Server {expected} PocketTSQL {actual}";
                    }
                    if (join)
                    {
                        var simple = await ReadProjection(local, Query(path, false));
                        if (simple != actual) return $"single {simple} joined {actual}";
                    }
                    if (hidden) return actual.Error == 207 ? null : $"expected hidden column error, got {actual}";
                    var output = path[0].Alias;
                    foreach (var step in path.Skip(1))
                        if (!step.Wildcard) output = step.Alias;
                    if (actual.Name != output || actual.Nullable != false)
                        return $"expected [{output}] INT NOT NULL, got {actual}";
                    var keys = string.Join(",", Enumerable.Range(1,9).Where(k => k >= path.Max(p => p.Min)));
                    return actual.Error == null && actual.Values == keys ? null : $"keys {keys}, got {actual}";
                }

                // The join preserves every key exactly once and can enable the native
                // optimizer. Compare both execution shapes to the same contract.
                foreach (bool join in new[] { false, true })
                {
                    if (await Difference(steps, join) is not string reason) continue;
                    for (int i = 0; steps.Count > 1 && i < steps.Count;)
                    {
                        var smaller = steps.ToList();
                        smaller.RemoveAt(i);
                        if (await Difference(smaller, join) is string reduced)
                        {
                            steps = smaller;
                            reason = reduced;
                            i = 0;
                        }
                        else i++;
                    }
                    Assert.Fail($"seed={seed} trial={trial} {reason}\n{create}; {insert}; {Query(steps, join)}");
                }
            }
        }
        finally
        {
            await Task.WhenAll(installed.Select(async conn =>
            {
                await Execute(conn, "USE master");
                await Execute(conn, $"DROP DATABASE [{db}]");
            }));
        }
    }

    private static async Task<ProjectionResult> ReadProjection(SqlConnection conn, string sql)
    {
        try
        {
            await using var cmd = new SqlCommand(sql, conn);
            await using var reader = await cmd.ExecuteReaderAsync();
            var schema = reader.GetColumnSchema();
            if (schema.Count != 1 || schema[0].DataTypeName != "int")
                return new("unexpected projection", "", -1);
            var col = schema[0];
            var values = new List<int>();
            while (await reader.ReadAsync()) values.Add(reader.GetInt32(0));
            return new(JsonSerializer.Serialize(new {
                col.ColumnName, col.DataTypeName, col.AllowDBNull, col.IsIdentity,
                col.ColumnSize, col.NumericPrecision, col.NumericScale
            }), string.Join(",", values), Name: col.ColumnName, Nullable: col.AllowDBNull);
        }
        catch (SqlException e) { return new($"{e.Class}/{e.State}", "", e.Number); }
    }
}
