using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task OutputConflictOrderAndAllocation()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        string key = Guid.NewGuid().ToString("N");
        string a = $"Src{key}", b = $"Dst{key}";

        async Task<List<string>> Run(SqlConnection conn)
        {
            var events = new List<string>();
            await Execute(conn,$"CREATE TABLE dbo.{a}(id int IDENTITY PRIMARY KEY,k int CONSTRAINT U_A{key} UNIQUE)");
            try
            {
                await Execute(conn,$"CREATE TABLE dbo.{b}(id int IDENTITY PRIMARY KEY,k int CONSTRAINT U_B{key} UNIQUE)");
                await Execute(conn,$"INSERT dbo.{a} VALUES(9); INSERT dbo.{b} VALUES(8)");
                await Execute(conn,"BEGIN TRAN");
                foreach (int v in new[] { 9, 8 })
                {
                    // The last source row also conflicts. A buffered write would
                    // report the wrong object for the second parameter value.
                    await using var cmd = new SqlCommand(
                        $"INSERT dbo.{a}(k) OUTPUT inserted.k INTO dbo.{b}(k) VALUES(1),(@v),(9)",conn);
                    cmd.Parameters.Add("@v",System.Data.SqlDbType.Int).Value = v;
                    var ex = await Assert.ThrowsAsync<SqlException>(() => cmd.ExecuteNonQueryAsync());
                    foreach (SqlError error in ex.Errors)
                        events.Add($"{error.Number}/{error.Class}/{error.State} {error.Message}");
                    await using var state = new SqlCommand($"SELECT @@TRANCOUNT,XACT_STATE(),(SELECT COUNT(*) FROM dbo.{a}),(SELECT COUNT(*) FROM dbo.{b})",conn);
                    await using var r = await state.ExecuteReaderAsync();
                    Assert.True(await r.ReadAsync());
                    events.Add($"{r.GetInt32(0)}/{r.GetInt16(1)}/{r.GetInt32(2)}/{r.GetInt32(3)}");
                }
                await Execute(conn,"ROLLBACK");
                await using var write = new SqlCommand($"INSERT dbo.{a}(k) OUTPUT inserted.k INTO dbo.{b}(k) VALUES(5),(6)",conn);
                events.Add($"affected={await write.ExecuteNonQueryAsync()}");
                foreach (var table in new[] { a,b })
                {
                    await using var query = new SqlCommand($"SELECT id,k FROM dbo.{table} ORDER BY id",conn);
                    await using var r = await query.ExecuteReaderAsync();
                    while (await r.ReadAsync()) events.Add($"{table} {r.GetInt32(0)}/{r.GetInt32(1)}");
                }
                return events;
            }
            finally
            {
                await Execute(conn,"IF @@TRANCOUNT > 0 ROLLBACK");
                await Execute(conn,$"DROP TABLE IF EXISTS dbo.{b}; DROP TABLE dbo.{a}");
            }
        }

        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        var expected = await Run(reference);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await Run(local);
        log.WriteLine(string.Join(Environment.NewLine,expected));
        log.WriteLine(string.Join(Environment.NewLine,actual));
        Assert.Equal(expected,actual);
    }
}
