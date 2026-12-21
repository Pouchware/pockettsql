using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task ImplicitReadComposition()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        foreach (var conn in new[] { reference, local })
        {
            if (conn == null) continue;
            await Execute(conn, "CREATE TABLE #Access(n int); INSERT #Access VALUES(7)");
            await Execute(conn, "SET IMPLICIT_TRANSACTIONS ON");
        }

        static async Task<(int value, int depth)> Observe(SqlConnection conn, string sql)
        {
            await using var cmd = new SqlCommand(sql, conn);
            int value;
            await using (var reader = await cmd.ExecuteReaderAsync())
            {
                Assert.True(await reader.ReadAsync(), sql);
                value = reader.GetInt32(0);
                Assert.False(await reader.ReadAsync(), sql);
                Assert.False(await reader.NextResultAsync(), sql);
            }
            await using var depth = new SqlCommand("SELECT @@TRANCOUNT", conn);
            int count = (int)(await depth.ExecuteScalarAsync())!;
            if (count != 0) await Execute(conn, "ROLLBACK");
            return (value, count);
        }

        string[] sinks = [
            "SELECT {0}",
            "DECLARE @v int; SELECT @v={0}; SELECT @v",
            "DECLARE @v int; SET @v={0}; SELECT @v",
            "DECLARE @v int={0}; SELECT @v"
        ];
        (string sql, bool reads)[] expressions = [
            ("{0}", true),
            ("COALESCE({0},0)", true),
            ("CASE WHEN 2>1 THEN {0} ELSE 7 END", true),
            ("CASE WHEN 2<1 THEN {0} ELSE 7 END", false),
            ("COALESCE(7,{0})", false),
            ("ISNULL(7,{0})", true),
            ("IIF(1=1,7,{0})", false),
            ("CASE WHEN 1=1 OR {0}=7 THEN 7 ELSE 0 END", false),
            ("CASE WHEN {0}=7 OR 1=1 THEN 7 ELSE 0 END", false),
            ("CASE WHEN 1=2 AND {0}=7 THEN 0 ELSE 7 END", false),
            ("CASE 1 WHEN 2 THEN {0} ELSE 7 END", false),
            ("CASE WHEN 1=1 THEN 7 WHEN {0}=7 THEN 0 END", false),
            ("CASE WHEN {0} BETWEEN 1 AND 10 THEN 7 ELSE 0 END", true),
        ];
        var failures = new List<string>();
        foreach (var source in new[] { "(SELECT 7)", "(SELECT MAX(n) FROM #Access)" })
        foreach (var expr in expressions)
        foreach (var sink in sinks)
        {
            var sql = string.Format(sink, string.Format(expr.sql, source));
            var expected = reference == null
                ? (7, expr.reads && source.Contains("#Access") ? 1 : 0)
                : await Observe(reference, sql);
            try
            {
                var actual = await Observe(local, sql);
                if (actual != expected) failures.Add($"{sql}: expected {expected}, got {actual}");
            }
            catch (SqlException ex)
            {
                failures.Add($"{sql}: {ex.Number} {ex.Message}");
                await Execute(local, "IF @@TRANCOUNT>0 ROLLBACK");
            }
        }
        Assert.True(failures.Count == 0, string.Join("\n", failures));
    }
}
