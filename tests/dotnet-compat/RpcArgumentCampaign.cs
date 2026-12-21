using System.Data;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task RpcArgumentCampaign(SqlConnection conn, List<string> events)
    {
        await Execute(conn, "CREATE TABLE dbo.RpcPairs (a INT NULL,b INT NULL)");
        await Execute(conn, "CREATE PROCEDURE dbo.RecordPair @a INT,@b INT AS INSERT dbo.RpcPairs VALUES(@a,@b)");
        foreach (var target in new[] { "dbo.RecordPair", "sp_executesql" })
        {
            foreach (var (label, names) in new (string, string[])[] {
                ("reordered", ["@b","@a"]), ("missing", ["@b"]),
                ("duplicate", ["@a","@b","@A"]), ("unknown", ["@a","@b","@extra"]),
                ("duplicateWithin", ["@a","@a"]), ("unknownWithin", ["@a","@extra"]),
                ("duplicateEarly", ["@a","@a","@b"]), ("unknownEarly", ["@extra","@a","@b"]),
                ("null", ["@a","@b"]), ("retry", ["@a","@b"])
            })
            {
                await Execute(conn, "DELETE FROM dbo.RpcPairs");
                await using var cmd = new SqlCommand(target, conn) { CommandType = CommandType.StoredProcedure };
                if (target == "sp_executesql")
                {
                    cmd.Parameters.Add("@stmt", SqlDbType.NVarChar, 200).Value = "INSERT dbo.RpcPairs VALUES(@a,@b)";
                    cmd.Parameters.Add("@params", SqlDbType.NVarChar, 100).Value = "@a INT,@b INT";
                }
                for (int i = 0; i < names.Length; i++)
                    cmd.Parameters.Add(names[i], SqlDbType.Int).Value = label == "null" && i == 0 ? DBNull.Value : i + 1;

                bool valid = label is "reordered" or "null" or "retry";
                try
                {
                    int affected = await cmd.ExecuteNonQueryAsync();
                    events.Add(JsonSerializer.Serialize(new { target, label, affected }));
                    Assert.True(valid, $"{target} unexpectedly accepted {label}");
                }
                catch (SqlException error)
                {
                    Assert.False(valid, $"{target} rejected {label} with {error.Number}");
                    events.Add(JsonSerializer.Serialize(new { target, label, error.Number, error.State, error.Class }));
                }

                await using var check = new SqlCommand("SELECT a,b FROM dbo.RpcPairs", conn);
                await using var rows = await check.ExecuteReaderAsync();
                Assert.Equal(valid, await rows.ReadAsync());
                if (valid)
                {
                    if (label == "null") Assert.True(rows.IsDBNull(0));
                    else Assert.Equal(label == "reordered" ? 2 : 1, rows.GetInt32(0));
                    Assert.Equal(label == "reordered" ? 1 : 2, rows.GetInt32(1));
                    events.Add(JsonSerializer.Serialize(new { target, label, a=Cell(rows,0), b=Cell(rows,1) }));
                    Assert.False(await rows.ReadAsync());
                }
            }
        }
    }
}
