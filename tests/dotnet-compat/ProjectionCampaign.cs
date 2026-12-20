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
            string[] names = ["k", "hidden", "other", "rank", "a.b"];
            for (int trial = 0; trial < 32; trial++)
            {
                var steps = Enumerable.Range(0, random.Next(1,6)).Select(i =>
                    new ProjectionStep(names[random.Next(names.Length)], random.Next(1,12),
                        i > 0 && random.Next(3) == 0)).ToList();
                bool hidden = trial % 4 == 0;
                bool star = random.Next(2) == 0;
                string Query(List<ProjectionStep> path)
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
                    return $"SELECT {output} FROM {source} q ORDER BY q.[{name}]";
                }

                async Task<string?> Difference(List<ProjectionStep> path)
                {
                    string sql = Query(path);
                    var actual = await ReadProjection(local, sql);
                    if (reference != null)
                    {
                        var expected = await ReadProjection(reference, sql);
                        if (expected != actual) return $"SQL Server {expected} PocketTSQL {actual}";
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

                if (await Difference(steps) is not string reason) continue;
                for (int i = 0; steps.Count > 1 && i < steps.Count;)
                {
                    var smaller = steps.ToList();
                    smaller.RemoveAt(i);
                    if (await Difference(smaller) is string reduced)
                    {
                        steps = smaller;
                        reason = reduced;
                        i = 0;
                    }
                    else i++;
                }
                Assert.Fail($"seed={seed} trial={trial} {reason}\n{create}; {insert}; {Query(steps)}");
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
