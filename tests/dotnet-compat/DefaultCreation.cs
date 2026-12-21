using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("twice")]
    [InlineData("unnamed")]
    [InlineData("identity")]
    [InlineData("same")]
    [InlineData("existing")]
    [InlineData("object")]
    [InlineData("table")]
    [InlineData("alter")]
    [InlineData("alterIdentity")]
    [InlineData("alterTwice")]
    [InlineData("alterMany")]
    [InlineData("different")]
    [InlineData("check")]
    [InlineData("primary")]
    [InlineData("unique")]
    [InlineData("foreign")]
    [InlineData("schema")]
    [InlineData("quoted")]
    [InlineData("sequence")]
    [InlineData("alterDefaultExisting")]
    [InlineData("onlyCase")]
    [InlineData("mixed")]
    [InlineData("case")]
    [InlineData("alterSame")]
    [InlineData("alterValid")]
    [InlineData("alterMixed")]
    public async Task DefaultCreation(string action)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var key = Guid.NewGuid().ToString("N");
        var owner = $"Parent{key}";
        var child = $"Child{key}";
        var name = $"df{key}";
        var schema = action == "schema" ? $"TestSchema{key}" : "dbo";
        var other = $"other{key}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            if (action == "schema") await Execute(client, $"CREATE SCHEMA {schema}");
            await Execute(client, $"CREATE TABLE dbo.{owner}(a int PRIMARY KEY CONSTRAINT {name} DEFAULT 1)");
            try
            {
                var columns = action switch {
                    "primary" => $"a int CONSTRAINT {name} PRIMARY KEY",
                    "unique" => $"a int CONSTRAINT {name} UNIQUE",
                    "check" => $"a int CONSTRAINT {name} CHECK (a>0)",
                    "foreign" => $"a int CONSTRAINT {name} REFERENCES dbo.{owner}(a)",
                    "onlyCase" => $"a int CONSTRAINT {name.ToUpperInvariant()} DEFAULT 3",
                    "quoted" => $"a int CONSTRAINT [{other} default] DEFAULT 3",
                    "schema" => $"a int CONSTRAINT {name} DEFAULT 3",
                    "sequence" => $"a int CONSTRAINT {other} DEFAULT 3, b int CONSTRAINT {name} DEFAULT 4",
                    "twice" => $"a int CONSTRAINT {other} DEFAULT 2 DEFAULT 3",
                    "unnamed" => "a int DEFAULT 2 DEFAULT 3",
                    "identity" => "a int IDENTITY DEFAULT 3",
                    "mixed" => $"a int CONSTRAINT {other} DEFAULT 2, b int CONSTRAINT {other} CHECK (b>0)",
                    "case" => $"a int CONSTRAINT {other} DEFAULT 2, b int CONSTRAINT {other.ToUpperInvariant()} DEFAULT 3",
                    "same" => $"a int CONSTRAINT {other} DEFAULT 2, b int CONSTRAINT {other} DEFAULT 3",
                    "existing" => $"a int CONSTRAINT {name} DEFAULT 2",
                    "object" => $"a int CONSTRAINT {owner} DEFAULT 2",
                    "table" => $"a int CONSTRAINT {child} DEFAULT 2",
                    _ => "a int NULL"
                };
                var sql = $"CREATE TABLE {schema}.{child}({columns})";
                if (action.StartsWith("alter"))
                {
                    await Execute(client, sql);
                    var add = action switch {
                        "alterSame" => $"b int CONSTRAINT {other} DEFAULT 2, c int CONSTRAINT {other} DEFAULT 3",
                        "alterValid" => "b int DEFAULT 2, DEFAULT 3 FOR a",
                        "alterMixed" => "b int, DEFAULT 3 FOR b",
                        "alterDefaultExisting" => $"CONSTRAINT {name} DEFAULT 3 FOR a",
                        "alterIdentity" => "b int IDENTITY DEFAULT 3",
                        "alterTwice" => "DEFAULT 2 FOR a, DEFAULT 3 FOR a",
                        "alterMany" => $"b int CONSTRAINT {other} DEFAULT 2, c int CONSTRAINT {name} DEFAULT 3",
                        _ => $"b int CONSTRAINT {name} DEFAULT 2"
                    };
                    sql = $"ALTER TABLE {schema}.{child} ADD {add}";
                }
                try { await Execute(client, sql); }
                catch (SqlException ex)
                {
                    foreach (SqlError error in ex.Errors)
                    {
                        log.WriteLine($"{reference} {error.Number} {error.Message}");
                        events.Add((error.Number,error.Class,error.State));
                    }
                }
                await using var cmd = new SqlCommand(
                    $"SELECT name FROM sys.columns WHERE object_id=OBJECT_ID('{schema}.{child}') ORDER BY column_id; " +
                    $"SELECT name,definition FROM sys.default_constraints WHERE parent_object_id=OBJECT_ID('dbo.{owner}') ORDER BY parent_column_id; " +
                    $"SELECT definition FROM sys.default_constraints WHERE parent_object_id=OBJECT_ID('{schema}.{child}') ORDER BY parent_column_id", client);
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync()) events.Add(("column", rows.GetString(0)));
                Assert.True(await rows.NextResultAsync());
                while (await rows.ReadAsync()) events.Add((rows.GetValue(0),rows.GetValue(1)));
                Assert.True(await rows.NextResultAsync());
                while (await rows.ReadAsync()) events.Add(("default", rows.GetValue(0)));
            }
            finally
            {
                await Execute(client, $"DROP TABLE IF EXISTS {schema}.{child}; DROP TABLE dbo.{owner}");
                if (action == "schema") await Execute(client, $"DROP SCHEMA {schema}");
            }
            return events;
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
