using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task DoomedTransactions()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        foreach (var conn in new[] { reference, local })
        {
            if (conn == null) continue;
            await Execute(conn, "CREATE TABLE #Doom(n int PRIMARY KEY); SET XACT_ABORT ON");
            foreach (var (operation, code) in new[] {
                ("SAVE TRAN other", 3930), ("BEGIN TRAN", 3930),
                ("ROLLBACK TRAN mark", 3931), ("ROLLBACK TRAN Root", 3931),
                ("ROLLBACK TRAN missing", 6401), ("COMMIT", 3930),
                ("INSERT #Doom VALUES(3)", 3930) })
            {
                var sql = $"""
                    BEGIN TRAN Root;
                    INSERT #Doom VALUES(1);
                    SAVE TRAN Root;
                    SAVE TRAN Mark;
                    INSERT #Doom VALUES(2);
                    BEGIN TRY
                      INSERT #Doom VALUES(1);
                    END TRY
                    BEGIN CATCH
                      BEGIN TRY
                        {operation};
                      END TRY
                      BEGIN CATCH
                        SELECT ERROR_NUMBER() AS err, ERROR_STATE() AS st,
                          @@TRANCOUNT AS depth, XACT_STATE() AS x, SUM(n) AS total FROM #Doom;
                      END CATCH;
                      IF @@TRANCOUNT>0 ROLLBACK;
                    END CATCH
                    """;
                var rows = (await ReadApplyRows(conn, sql)).Rows;
                Assert.True(rows == $"[[{code},1,1,-1,3]]", $"{operation} returned {rows}");
                Assert.Equal("[[0]]", (await ReadApplyRows(conn, "SELECT COUNT(*) AS n FROM #Doom")).Rows);
            }
        }
    }
}
