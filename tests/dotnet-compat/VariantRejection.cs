using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task VariantRejection()
    {
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();

        static async Task<string> Outcome(SqlConnection db, string sql)
        {
            await using var cmd = new SqlCommand(sql, db);
            try { await cmd.ExecuteNonQueryAsync(); return "success"; }
            catch (SqlException e)
            {
                return string.Join(",",e.Errors.Cast<SqlError>().Select(err => $"{err.Number}/{err.Class}/{err.State}"));
            }
        }
        foreach (var db in new[] {reference,local})
            await Execute(db, "CREATE TABLE #Rejected (v sql_variant)");
        var failures = new List<string>();
        foreach (var type in new[] {"nvarchar(max)", "varchar(max)", "varbinary(max)", "xml"})
        foreach (var input in new[] {"NULL", "'a'"})
        {
            var x = $"CAST({input} AS {type})";
            foreach (var sql in new[] {
                $"SELECT CAST({x} AS sql_variant)", $"SELECT TRY_CONVERT(sql_variant,{x})",
                $"SELECT SQL_VARIANT_PROPERTY({x},'BaseType')",
                $"SELECT CASE WHEN CAST(1 AS sql_variant)={x} THEN 1 END",
                $"DECLARE @v sql_variant={x}", $"INSERT #Rejected VALUES({x})",
                $"INSERT #Rejected SELECT {x}", $"UPDATE #Rejected SET v={x} WHERE 1=0"
            })
            {
                string expected = await Outcome(reference,sql);
                Assert.NotEqual("success",expected);
                string actual = await Outcome(local,sql);
                if (actual != expected) failures.Add($"{sql} expected {expected} actual {actual}");
            }
        }
        const string count = "SELECT COUNT(*) AS n FROM #Rejected";
        Assert.Equal(await ReadScalarSnapshot(reference,count), await ReadScalarSnapshot(local,count));
        Assert.True(failures.Count==0, string.Join("\n",failures));

        foreach (var db in new[] {reference,local})
        {
            await Execute(db, "INSERT #Rejected VALUES (1),(CAST(2 AS bigint))");
            await Execute(db, "INSERT #Rejected SELECT CAST(3 AS smallint)");
        }
        foreach (var sql in new[] {
            "SELECT COUNT(*) AS n FROM #Rejected WHERE SQL_VARIANT_PROPERTY(v,'BaseType')='bigint'",
            "SELECT COUNT(*) AS n FROM #Rejected WHERE SQL_VARIANT_PROPERTY(v,'BaseType')='smallint'",
            "SELECT CAST(CAST(REPLICATE('x',8000) AS varchar(8000)) AS sql_variant) AS v",
            "SELECT CAST(CAST(REPLICATE(N'x',4000) AS nvarchar(4000)) AS sql_variant) AS v",
            "SELECT CAST(CAST(0x0123 AS binary(8000)) AS sql_variant) AS v"
        })
            Assert.Equal(await ReadScalarSnapshot(reference,sql), await ReadScalarSnapshot(local,sql));
    }
}
