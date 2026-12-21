using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task OmittedConflictKeys()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        string name = $"Omitted{Guid.NewGuid():N}";
        async Task<List<string>> Run(SqlConnection conn)
        {
            var events = new List<string>();
            await Execute(conn, $"CREATE TABLE dbo.{name}(k int NOT NULL, d int NOT NULL DEFAULT 17, n int NULL, CONSTRAINT U_{name} UNIQUE(n,k,d))");
            try
            {
                await Execute(conn, $"INSERT dbo.{name}(k) VALUES(1),(2)");
                foreach (bool rpc in new[] { false, true })
                {
                    await using var cmd = new SqlCommand($"INSERT dbo.{name}(k) VALUES({(rpc ? "@v" : "1")})", conn);
                    if (rpc) cmd.Parameters.Add("@v", System.Data.SqlDbType.Int).Value = 2;
                    var ex = await Assert.ThrowsAsync<SqlException>(() => cmd.ExecuteNonQueryAsync());
                    foreach (SqlError error in ex.Errors)
                        events.Add($"{error.Number}/{error.Class}/{error.State} {error.Message}");
                }
                await using var query = new SqlCommand($"SELECT k,d,n FROM dbo.{name} ORDER BY k", conn);
                await using var rows = await query.ExecuteReaderAsync();
                while (await rows.ReadAsync())
                    events.Add($"{rows.GetInt32(0)}/{rows.GetInt32(1)}/{rows.IsDBNull(2)}");
                return events;
            }
            finally
            {
                await Execute(conn,$"DROP TABLE dbo.{name}");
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

    [Fact]
    public async Task ReusedParameterizedConflictKeys()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        string name = $"Batch{Guid.NewGuid():N}";
        async Task<List<string>> Run(SqlConnection conn)
        {
            var events = new List<string>();
            await Execute(conn,$"CREATE TABLE dbo.{name}(k int NOT NULL,n int NOT NULL, CONSTRAINT U_{name} UNIQUE(k,n))");
            try
            {
                await Execute(conn,$"INSERT dbo.{name} VALUES(1,7),(2,7)");
                await using var cmd = new SqlCommand($"INSERT dbo.{name} VALUES(10,7),(@v,7),(20,7)",conn);
                var v = cmd.Parameters.Add("@v",System.Data.SqlDbType.Int);
                foreach (int value in new[] { 1,2,1 })
                {
                    v.Value = value;
                    var ex = await Assert.ThrowsAsync<SqlException>(() => cmd.ExecuteNonQueryAsync());
                    foreach (SqlError error in ex.Errors)
                        events.Add($"{error.Number}/{error.Class}/{error.State} {error.Message}");
                }
                await using var single = new SqlCommand($"INSERT dbo.{name}(n,k) VALUES(7,@v)",conn);
                var input = single.Parameters.Add("@v",System.Data.SqlDbType.Int);
                foreach (int value in new[] { 1,2,1 })
                {
                    input.Value = value;
                    var ex = await Assert.ThrowsAsync<SqlException>(() => single.ExecuteNonQueryAsync());
                    foreach (SqlError error in ex.Errors)
                        events.Add($"{error.Number}/{error.Class}/{error.State} {error.Message}");
                }
                single.CommandText = $"INSERT dbo.{name}(n,k) VALUES(7,@v+1)";
                input.Value = 1;
                var computed = await Assert.ThrowsAsync<SqlException>(() => single.ExecuteNonQueryAsync());
                foreach (SqlError error in computed.Errors)
                    events.Add($"{error.Number}/{error.Class}/{error.State} {error.Message}");
                await using var update = new SqlCommand($"UPDATE dbo.{name} SET k=@v WHERE k=2",conn);
                update.Parameters.Add("@v",System.Data.SqlDbType.Int).Value = 1;
                var updateError = await Assert.ThrowsAsync<SqlException>(() => update.ExecuteNonQueryAsync());
                foreach (SqlError error in updateError.Errors)
                    events.Add($"{error.Number}/{error.Class}/{error.State} {error.Message}");
                await using var query = new SqlCommand($"SELECT COUNT(*) FROM dbo.{name}",conn);
                events.Add($"count={await query.ExecuteScalarAsync()}");
                return events;
            }
            finally
            {
                await Execute(conn,$"DROP TABLE dbo.{name}");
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

    [Fact]
    public async Task OutputConflictOrderAndAllocation()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        string key = Guid.NewGuid().ToString("N");
        string a = $"Src{key}", b = $"Dst{key}", shared = $"Both{key}";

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
                // A decreasing counter shared by the source and destination.
                // Row two fails at its destination, so four allocations survive.
                await Execute(conn,$"CREATE TABLE dbo.{shared}(id int IDENTITY(50,-3) PRIMARY KEY,k int CONSTRAINT U_S{key} UNIQUE)");
                await Execute(conn,$"INSERT dbo.{shared} VALUES(12)");
                await using var failure = new SqlCommand(
                    $"INSERT dbo.{shared} OUTPUT inserted.k+10 INTO dbo.{shared}(k) VALUES(1),(2),(3)",conn);
                var sharedError = await Assert.ThrowsAsync<SqlException>(() => failure.ExecuteNonQueryAsync());
                foreach (SqlError error in sharedError.Errors)
                    events.Add($"{error.Number}/{error.Class}/{error.State} {error.Message}");
                await using var success = new SqlCommand(
                    $"INSERT dbo.{shared} OUTPUT inserted.k+20 INTO dbo.{shared}(k) VALUES(4),(5);" +
                    $"SELECT CAST(SCOPE_IDENTITY() AS int),CAST(@@IDENTITY AS int); SELECT id,k FROM dbo.{shared} ORDER BY id DESC",conn);
                await using var values = await success.ExecuteReaderAsync();
                do
                {
                    events.Add("result");
                    while (await values.ReadAsync()) events.Add($"{values.GetInt32(0)}/{values.GetInt32(1)}");
                } while (await values.NextResultAsync());
                return events;
            }
            finally
            {
                await Execute(conn,"IF @@TRANCOUNT > 0 ROLLBACK");
                await Execute(conn,$"DROP TABLE IF EXISTS dbo.{shared}; DROP TABLE IF EXISTS dbo.{b}; DROP TABLE dbo.{a}");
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
