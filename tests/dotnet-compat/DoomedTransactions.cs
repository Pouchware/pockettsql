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
            var caughtRaise = await ReadApplyRows(conn, """
                BEGIN TRAN;
                BEGIN TRY RAISERROR('soft err',16,1); END TRY
                BEGIN CATCH SELECT XACT_STATE() AS x; ROLLBACK; END CATCH;
                """);
            Assert.Equal("[[-1]]", caughtRaise.Rows);
            await Execute(conn, "BEGIN TRAN");
            var raised = await Assert.ThrowsAsync<SqlException>(() => Execute(conn, "RAISERROR('soft err',16,1)"));
            Assert.Equal(50000, raised.Number);
            Assert.Equal("[[1]]", (await ReadApplyRows(conn, "SELECT XACT_STATE() AS x")).Rows);
            await Execute(conn, "ROLLBACK");
            foreach (var rpc in new[] { false, true })
            foreach (var abort in new[] { false, true })
            foreach (var caught in new[] { false, true })
            {
                await Execute(conn, abort ? "SET XACT_ABORT ON" : "SET XACT_ABORT OFF");
                await Execute(conn, "BEGIN TRAN; INSERT #Doom VALUES(1)");
                var fail = "THROW 50000, 'failure', 7;";
                var body = caught ? $"BEGIN TRY {fail} END TRY BEGIN CATCH SELECT XACT_STATE(); END CATCH" : fail;
                await using var cmd = new SqlCommand("INSERT #Doom VALUES(" + (rpc ? "@n" : "2") + "); " + body, conn);
                if (rpc) cmd.Parameters.Add("@n", System.Data.SqlDbType.Int).Value = 2;
                if (caught)
                {
                    await using var reader = await cmd.ExecuteReaderAsync();
                    Assert.True(await reader.ReadAsync());
                    Assert.Equal(abort ? -1 : 1, Convert.ToInt32(reader.GetValue(0)));
                    if (abort)
                    {
                        var cleanup = await Assert.ThrowsAsync<SqlException>(() => reader.NextResultAsync());
                        Assert.Equal(3998, cleanup.Number);
                    }
                    else Assert.False(await reader.NextResultAsync());
                }
                else
                {
                    var error = await Assert.ThrowsAsync<SqlException>(() => cmd.ExecuteNonQueryAsync());
                    Assert.Equal(50000, error.Number);
                    Assert.Equal(7, error.State);
                }
                Assert.Equal(abort ? "[[0]]" : "[[1]]", (await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS depth")).Rows);
                if (!abort) await Execute(conn, "COMMIT");
                Assert.Equal(abort ? "[[0]]" : "[[2]]", (await ReadApplyRows(conn, "SELECT COUNT(*) AS n FROM #Doom")).Rows);
                await Execute(conn, "DELETE FROM #Doom");
            }
        }
    }
}
