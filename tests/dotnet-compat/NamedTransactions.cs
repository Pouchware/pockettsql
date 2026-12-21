using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task NamedTransactions()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        if (reference != null) await Execute(reference, "USE tempdb");
        var table = "dbo.Marks_" + Guid.NewGuid().ToString("N");

        async Task<List<string>> Observe(SqlConnection conn)
        {
            var events = new List<string>();
            await Execute(conn, $"CREATE TABLE {table}(id INT NOT NULL)");
            async Task Step(string sql)
            {
                try { events.Add("ok " + await Execute(conn, sql)); }
                catch (SqlException e) { events.Add($"error {e.Number} {e.Class} {e.State}"); }
            }
            async Task CaptureState()
            {
                var snapshot = await ReadApplyRows(conn,
                    $"SELECT @@TRANCOUNT AS depth,XACT_STATE() AS state,COUNT(*) AS n, SUM(id) AS total FROM {table}");
                events.Add(snapshot.Rows);
            }
            try
            {
                foreach (var isolation in new[] { "READ COMMITTED", "SERIALIZABLE" })
                foreach (var (root, mark, target) in new[] {
                    ("Root","Mark","root"), ("Root","Mark","Root"),
                    ("Root","Root","Root"), ("Root","Mark","mark"),
                    ("Root","[Ä]","[ä]"), ("Root","[Mark ]","Mark"),
                    ("Root","[@mark]","[@mark]"), ("[@root]","Mark","[@root]"),
                    ("Root","Mark","InnerTx"), ("Root","Mark","Absent"),
                })
                {
                    events.Add($"{isolation} {root} {mark} {target}");
                    await Execute(conn, $"SET TRANSACTION ISOLATION LEVEL {isolation}");
                    await Step($"BEGIN TRAN {root}");
                    await Step($"INSERT {table} VALUES (1)");
                    await Step($"SAVE TRAN {mark}");
                    await Step("BEGIN TRAN InnerTx");
                    await Step($"INSERT {table} VALUES (2)");
                    await Step($"SAVE TRAN {mark}");
                    await Step($"INSERT {table} VALUES (4)");
                    await Step($"ROLLBACK TRAN {target}");
                    await CaptureState();
                    var full = target == root && mark != root;
                    var missing = target is "root" or "InnerTx" or "Absent";
                    Assert.Equal(missing ? "error 6401 16 1" : "ok -1", events[^2]);
                    Assert.Equal(full ? "[[0,1,0,null]]" : missing ? "[[2,1,3,7]]" : "[[2,1,2,3]]", events[^1]);
                    await Execute(conn, "IF @@TRANCOUNT > 0 ROLLBACK");
                    await CaptureState();
                    Assert.Equal("[[0,1,0,null]]", events[^1]);
                    Assert.Equal("[[0,0]]", (await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS d,XACT_STATE() AS s")).Rows);
                    await Execute(conn, $"DELETE FROM {table}");
                }
            }
            finally
            {
                await Execute(conn, "IF @@TRANCOUNT > 0 ROLLBACK");
                await Execute(conn, $"DROP TABLE IF EXISTS {table}");
            }
            return events;
        }
        var expected = reference == null ? null : await Observe(reference);
        var actual = await Observe(local);
        if (expected != null)
        {
            var diffs = actual.Select((v,i) => v == expected[i] ? "" :
                $"{actual[i-i%11]} step {i%11} {v} expected {expected[i]}").Where(v => v != "");
            Assert.True(expected.SequenceEqual(actual), string.Join("\n",diffs));
        }
    }

    [Fact]
    public async Task NamedTransactionsVariableDomains()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        const string prefix = "abcdefghijklmnopqrstuvwxyzABCDEF";
        foreach (var conn in new[] { reference, local })
        {
            if (conn == null) continue;
            await Execute(conn, "CREATE TABLE #Marks(i int)");
            try
            {
                foreach (var verb in new[] { "BEGIN", "SAVE", "ROLLBACK", "COMMIT" })
                {
                    var invalid = $"INSERT #Marks VALUES (7); {verb} TRAN {prefix}x";
                    var error = await Assert.ThrowsAsync<SqlException>(() => Execute(conn,invalid));
                    Assert.Equal((103,15,2), (error.Number,(int)error.Class,(int)error.State));
                    Assert.Equal("[]", (await ReadApplyRows(conn,"SELECT i FROM #Marks")).Rows);
                }
                foreach (var (value, target, depth) in new[] {
                    ("NULL", "@n", 0), ("N'NULL'", "@n", 1),
                    ("N' Root'", "[ Root]", 1), ($"N'{prefix}x'", prefix, 1)
                })
                {
                    await Execute(conn, $"DECLARE @n nvarchar(80)={value}; BEGIN TRAN; INSERT #Marks VALUES (1); SAVE TRAN @n; INSERT #Marks VALUES (2); ROLLBACK TRAN {target}");
                    Assert.Equal($"[[{depth}]]", (await ReadApplyRows(conn,"SELECT @@TRANCOUNT AS d")).Rows);
                    Assert.Equal(depth == 0 ? "[]" : "[[1]]", (await ReadApplyRows(conn,"SELECT i FROM #Marks")).Rows);
                    if (depth > 0) await Execute(conn, "ROLLBACK");
                }
                await Execute(conn, "BEGIN TRAN; INSERT #Marks VALUES (1)");
                foreach (var (declaration, number, state) in new[] { ("int=123",3914,0), ("nvarchar(32)=N''",6401,2) })
                {
                    var error = await Assert.ThrowsAsync<SqlException>(() =>
                        Execute(conn,$"DECLARE @n {declaration}; ROLLBACK TRAN @n"));
                    Assert.Equal((number,16,state),(error.Number,(int)error.Class,(int)error.State));
                    Assert.Equal("[[1]]", (await ReadApplyRows(conn,"SELECT i FROM #Marks")).Rows);
                }
            }
            finally
            {
                await Execute(conn, "IF @@TRANCOUNT > 0 ROLLBACK");
                await Execute(conn, "DROP TABLE #Marks");
            }
        }
    }

    [Fact]
    public async Task DriverTransactions()
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        await OpenArithmeticReference(reference);
        foreach (var conn in new[] { reference, local })
        {
            if (conn == null) continue;
            await Execute(conn, "CREATE TABLE #TxWire (n int)");
            foreach (var (level, code) in new[] {
                (System.Data.IsolationLevel.ReadUncommitted, 1),
                (System.Data.IsolationLevel.ReadCommitted, 2),
                (System.Data.IsolationLevel.RepeatableRead, 3),
                (System.Data.IsolationLevel.Serializable, 4)
            })
            {
                using var tx = conn.BeginTransaction(level, "OuterTx");
                async Task<int> Scalar(string sql)
                {
                    await using var cmd = new SqlCommand(sql, conn, tx);
                    return Convert.ToInt32(await cmd.ExecuteScalarAsync());
                }
                Assert.Equal(code, await Scalar("SELECT transaction_isolation_level FROM sys.dm_exec_sessions WHERE session_id=@@SPID"));
                await Scalar("INSERT #TxWire VALUES(1)");
                tx.Save("Checkpoint");
                await Scalar("INSERT #TxWire VALUES(2)");
                tx.Rollback("Checkpoint");
                Assert.Equal(1, await Scalar("SELECT SUM(n) FROM #TxWire"));
                Assert.Equal(1, await Scalar("SELECT @@TRANCOUNT"));
                tx.Rollback("OuterTx");
                Assert.Equal("[[0]]", (await ReadApplyRows(conn, "SELECT COUNT(*) AS n FROM #TxWire")).Rows);
            }
            // End a driver-owned transaction with SQL, then reuse the connection.
            foreach (var rpc in new[] { false, true })
            foreach (var commit in new[] { false, true })
            {
                await Execute(conn, "DELETE FROM #TxWire");
                using var tx = conn.BeginTransaction();
                await using var cmd = new SqlCommand(
                    "INSERT #TxWire VALUES(" + (rpc ? "@n" : "7") + "); " +
                    (commit ? "COMMIT" : "ROLLBACK"), conn, tx);
                if (rpc) cmd.Parameters.Add("@n", System.Data.SqlDbType.Int).Value = 7;
                if (rpc)
                {
                    var error = await Assert.ThrowsAsync<SqlException>(() => cmd.ExecuteNonQueryAsync());
                    Assert.Equal(266, error.Number);
                    Assert.Equal(16, error.Class);
                    Assert.Equal(2, error.State);
                }
                else await cmd.ExecuteNonQueryAsync();
                Assert.Null(tx.Connection);
                Assert.Equal(commit ? "[[1]]" : "[[0]]",
                    (await ReadApplyRows(conn, "SELECT COUNT(*) AS n FROM #TxWire")).Rows);
            }
            using (var tx = conn.BeginTransaction())
            {
                await using var cmd = new SqlCommand("SELECT @n AS n; COMMIT", conn, tx);
                cmd.Parameters.Add("@n", System.Data.SqlDbType.Int).Value = 23;
                await using var reader = await cmd.ExecuteReaderAsync();
                Assert.True(await reader.ReadAsync());
                Assert.Equal(23, reader.GetInt32(0));
                var mismatch = await Assert.ThrowsAsync<SqlException>(() => reader.NextResultAsync());
                Assert.Equal(266, mismatch.Number);
                Assert.Null(tx.Connection);
            }
            foreach (var sql in new[] { "EXEC(N'BEGIN TRAN')", "EXEC sp_executesql N'BEGIN TRAN'" })
            {
                var error = await Assert.ThrowsAsync<SqlException>(() => Execute(conn, sql));
                Assert.Equal(266, error.Number);
                Assert.Equal(16, error.Class);
                Assert.Equal(2, error.State);
                Assert.Equal("[[1]]", (await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS n")).Rows);
                await Execute(conn, "ROLLBACK");
            }
            await Execute(conn, "SET IMPLICIT_TRANSACTIONS ON");
            await using (var insert = new SqlCommand("INSERT #TxWire VALUES(@n)", conn))
            {
                insert.Parameters.Add("@n", System.Data.SqlDbType.Int).Value = 9;
                await insert.ExecuteNonQueryAsync();
            }
            Assert.Equal("[[1]]", (await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS n")).Rows);
            await Execute(conn, "ROLLBACK; SET IMPLICIT_TRANSACTIONS OFF");
            await Execute(conn, "SET IMPLICIT_TRANSACTIONS ON");
            using (var tx = conn.BeginTransaction())
            {
                await using var depth = new SqlCommand("SELECT @@TRANCOUNT", conn, tx);
                Assert.Equal(1, Convert.ToInt32(await depth.ExecuteScalarAsync()));
                tx.Rollback();
            }
            await Execute(conn, "SET IMPLICIT_TRANSACTIONS ON; BEGIN TRAN Root");
            Assert.Equal("[[2]]", (await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS n")).Rows);
            var invalidName = await Assert.ThrowsAsync<SqlException>(() => Execute(conn, "ROLLBACK TRAN Root"));
            Assert.Equal(6401, invalidName.Number);
            await Execute(conn, "BEGIN TRAN");
            Assert.Equal("[[3]]", (await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS n")).Rows);
            await Execute(conn, "COMMIT; COMMIT");
            Assert.Equal("[[1]]", (await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS n")).Rows);
            await Execute(conn, "ROLLBACK; SET IMPLICIT_TRANSACTIONS OFF");
            foreach (var (sql, depth) in new[] {
                ("SELECT 1 UNION ALL SELECT 2", 0),
                ("SELECT (SELECT 1)", 0),
                ("SELECT * FROM (VALUES (1)) v(n)", 0),
                ("SELECT * FROM (SELECT 1 AS n) d", 0),
                ("WITH q AS (SELECT 1 AS n) SELECT * FROM q", 0),
                ("SELECT 1 WHERE EXISTS (SELECT 1)", 0),
                ("SELECT value FROM STRING_SPLIT('x,y', ',')", 0),
                ("SELECT value FROM OPENJSON(N'[1]')", 0),
                ("DECLARE @x INT; SELECT @x = n FROM #TxWire", 1),
                ("DECLARE @x INT; SELECT @x = (SELECT MAX(n) FROM #TxWire)", 1),
                ("SELECT COALESCE((SELECT MAX(n) FROM #TxWire), 0)", 1),
                ("SELECT 1 WHERE EXISTS (SELECT 1 FROM #TxWire)", 1),
                ("SELECT * FROM #TxWire WHERE 1=0", 1),
                ("WITH q AS (SELECT n FROM #TxWire) SELECT * FROM q", 1)
            })
            {
                await Execute(conn, "SET IMPLICIT_TRANSACTIONS ON");
                await Execute(conn, sql);
                var actual = (await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS n")).Rows;
                Assert.True(actual == $"[[{depth}]]", $"{sql}: expected {depth}, got {actual}");
                if (depth != 0) await Execute(conn, "ROLLBACK");
                await Execute(conn, "SET IMPLICIT_TRANSACTIONS OFF");
            }
        }
    }
}
