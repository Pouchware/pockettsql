using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;
using Xunit.Abstractions;

namespace DotnetCompat;

[Collection("PocketTSQL")]
public sealed partial class TypedOracleTests(PocketTSQLServerFixture fx, ITestOutputHelper log)
{
    private static string Workload(string file) => File.ReadAllText(Path.Combine(
        PocketTSQLServerFixture.FindRepoRoot(), "crates", "pockettsql-server", "tests",
        "corpus", "workloads", file));

    // Do not route exact SQL numerics through CLR decimal (only 28-29 digits).
    private static object? Cell(SqlDataReader reader, int i)
    {
        if (reader.IsDBNull(i)) return null;
        if (reader.GetDataTypeName(i) is "decimal" or "numeric")
        {
            var n = reader.GetSqlDecimal(i);
            return new { n.IsPositive, n.Scale, n.Data };
        }
        // Variant columns can change base type from row to row. Preserve
        // that discriminator even when different types serialize identically.
        if (reader.GetDataTypeName(i) == "sql_variant")
        {
            var inner = reader.GetSqlValue(i);
            if (inner is System.Data.SqlTypes.SqlDecimal d)
                return new { d.IsPositive, d.Precision, d.Scale, d.Data };
            return new { BaseType = inner.GetType().Name, Value = SnapshotValue(reader.GetValue(i)) };
        }
        return SnapshotValue(reader.GetValue(i));
    }

    private static object SnapshotValue(object input)
    {
        return input switch
        {
            float x => BitConverter.SingleToInt32Bits(x),
            double x => BitConverter.DoubleToInt64Bits(x),
            DateTime dt => dt.Ticks,
            DateTimeOffset dto => new { dto.Ticks, Offset = dto.Offset.Ticks },
            TimeSpan ts => ts.Ticks,
            byte[] bytes => Convert.ToHexString(bytes),
            var value => value
        };
    }

    private static async Task DecimalLengths(SqlConnection conn, List<string> events)
    {
        await using (var cmd = new SqlCommand("""
            SELECT 2147483648, -2147483648, 9223372036854775807, 2147483649/2,
                   1.00/2, 1.0/CAST(2 AS INT), 1.00/CAST(2 AS INT),
                   12.34-1, 12.34%3,
                   CAST(1.23456749999999999999 AS DECIMAL(38,20))*CAST(1 AS DECIMAL(38,20))
            """, conn))
        {
            await using var reader = await cmd.ExecuteReaderAsync();
            var columns = reader.GetColumnSchema().Select(c => new { c.DataTypeName, c.NumericPrecision, c.NumericScale }).ToArray();
            Assert.True(await reader.ReadAsync());
            Assert.Equal(int.MinValue, reader.GetInt32(1));
            var expected = new (byte Precision, byte Scale)[] {
                (10,0),(19,0),(16,6),(7,6),(13,12),(14,13),(5,2),(3,2),(38,6)
            };
            var actual = Enumerable.Range(0,reader.FieldCount).Where(i => i != 1)
                .Select(i => reader.GetSqlDecimal(i)).Select(n => (n.Precision,n.Scale)).ToArray();
            Assert.Equal(expected, actual);
            Assert.Equal(1073741824.5m, reader.GetDecimal(3));
            Assert.Equal(1.234567m, reader.GetDecimal(9));
            events.Add(JsonSerializer.Serialize(new { columns, row = Enumerable.Range(0,reader.FieldCount).Select(i => Cell(reader,i)).ToArray() }));
            Assert.False(await reader.ReadAsync());
        }
        foreach (var bits in new[] { 32, 64, 96 })
        foreach (var delta in new[] { -1, 0, 1 })
        foreach (var scale in new[] { 0, 2, 30 })
        foreach (var sign in new[] { "", "-" })
        {
            var magnitude = (System.Numerics.BigInteger.One << bits) + delta;
            var digits = magnitude.ToString(System.Globalization.CultureInfo.InvariantCulture).PadLeft(scale + 1, '0');
            var literal = sign + (scale == 0 ? digits : digits.Insert(digits.Length - scale, "."));
            var sql = $"SELECT DATALENGTH(CAST('{literal}' AS DECIMAL(38,{scale}))) AS BytesUsed";
            await using var cmd = new SqlCommand(sql, conn);
            await using var reader = await cmd.ExecuteReaderAsync();
            Assert.True(await reader.ReadAsync());
            var bytes = reader.GetInt32(0);
            events.Add(JsonSerializer.Serialize(new { sql, bytes }));
            Assert.False(await reader.ReadAsync());
        }
    }

    private static async Task<int> Execute(SqlConnection conn, string sql)
    {
        await using var cmd = new SqlCommand(sql, conn);
        return await cmd.ExecuteNonQueryAsync();
    }

    // Only ordered or singleton queries enter this exact-order comparison.
    private static async Task<List<string>> Capture(SqlConnection conn)
    {
        var events = new List<string>();
        void Record(object entry) => events.Add(JsonSerializer.Serialize(entry));
        var numericRows = 0;
        var caughtAbs = false;
        var reviews = new List<(int Shift, int Count, int Running)>();
        var unflagged = new List<int>();
        var allocations = new List<(int Order, int Sku, int Quantity, int Received, int Remaining)>();
        var purchases = new List<(int Part, int Needed, int Stock, int Missing, decimal? Cost)>();
        var balances = new List<(int Account, int Entry, decimal Amount, decimal Balance)>();
        var changed = await Execute(conn, Workload("oee_setup.sql"));
        Record(new { changed });
        await Execute(conn, @"CREATE TABLE EventStock(k INT PRIMARY KEY,v INT);
            INSERT EventStock VALUES(1,10),(2,20);
            CREATE TABLE EventAudit(op INT,total INT,old_n INT,new_n INT,old_sum INT,new_sum INT);");
        foreach (var (op, action) in new[] { (1,"INSERT"), (2,"UPDATE"), (3,"DELETE") })
            await Execute(conn, $@"CREATE TRIGGER CaptureEvent{op} ON EventStock AFTER {action} AS BEGIN
                DECLARE @total INT=@@ROWCOUNT;
                INSERT EventAudit SELECT {op},@total,(SELECT COUNT(*) FROM deleted),(SELECT COUNT(*) FROM inserted),
                    (SELECT SUM(v) FROM deleted),(SELECT SUM(v) FROM inserted);
                END");
        var membership = Workload("numeric_membership.sql");
        var sets = new Dictionary<string, List<int>>();
        foreach (string sql in new[] {
            Workload("oee.sql"),
            Workload("shift_review.sql"),
            Workload("ledger.sql"),
            Workload("numeric_projection.sql"),
            Workload("bom.sql"),
            Workload("fulfillment.sql"),
            Workload("key_metadata.sql"),
            membership,
            Workload("merge_snapshot.sql"),
            Workload("merge_events.sql"),
            Workload("transition_output.sql"),
            "MERGE MergeTickets AS t USING (VALUES(1,2),(1,3)) AS s(k,v) ON t.BatchId=s.k WHEN MATCHED THEN UPDATE SET BatchId=s.v;",
            "SELECT Ticket,BatchId,Label FROM MergeTickets ORDER BY Ticket",
            Workload("rowcount.sql"),
            Workload("identity_limits.sql"),
            "SELECT CAST(SCOPE_IDENTITY() AS INT) AS NewBatchIdentity, CAST(@@IDENTITY AS INT) AS ConnectionIdentity",
            "SELECT CAST(NULL AS NVARCHAR(5)) AS N, N'NULL' AS T, N'x  ' AS P, 0x00FF AS B; SELECT 1 AS I UNION ALL SELECT 1",
            "BEGIN TRAN; UPDATE ShiftPlan SET GoodUnits=0 WHERE ShiftId=1; SELECT @@TRANCOUNT AS Depth, GoodUnits FROM ShiftPlan WHERE ShiftId=1; ROLLBACK; SELECT @@TRANCOUNT AS Depth, GoodUnits FROM ShiftPlan WHERE ShiftId=1",
            "SELECT CAST(2147483647 AS INT) + 1 AS OverflowValue",
            "SELECT ShiftId, TotalUnits, GoodUnits FROM ShiftPlan ORDER BY ShiftId"
        })
        {
            await using var cmd = new SqlCommand(sql, conn);
            try
            {
                await using var reader = await cmd.ExecuteReaderAsync();
                do
                {
                    if (reader.FieldCount == 0) continue;
                    var columns = reader.GetColumnSchema().Select(c => new {
                        c.ColumnName, c.DataTypeName, c.ColumnSize, c.NumericPrecision,
                        c.NumericScale, c.AllowDBNull
                    }).ToArray();
                    Record(new { columns });
                    var key = reader.GetName(0);
                    if (sql == membership) sets.Add(key, new());
                    while (await reader.ReadAsync())
                    {
                        var row = Enumerable.Range(0, reader.FieldCount).Select(i => Cell(reader,i)).ToArray();
                        if (sql == membership)
                        {
                            sets[key].Add(reader.GetInt32(0));
                            Record(new { membershipSet = key, row });
                            if (key == "pulse_id")
                                Assert.Equal(reader.GetDateTimeOffset(2).UtcTicks, reader.GetDateTimeOffset(3).UtcTicks);
                            if (key == "left_id") Assert.Equal(reader.GetInt32(0), reader.GetInt32(1));
                        }
                        else Record(new { row });
                        if (reader.FieldCount == 8 && reader.GetName(1) == "truncated_amount")
                        {
                            numericRows++;
                            if (reader.GetInt32(0) == 1)
                            {
                                Assert.Equal(-9007199254740993m, reader.GetDecimal(1));
                                Assert.Equal(-9007199254740994m, reader.GetDecimal(2));
                                Assert.Equal(9007199254740993.75m, reader.GetDecimal(3));
                                Assert.Equal(-1L, reader.GetInt64(7));
                            }
                        }
                        if (key == "abs_error")
                        {
                            Assert.Equal(8115, reader.GetInt32(0));
                            Assert.Equal(2, reader.GetInt32(1));
                            caughtAbs = true;
                        }
                        if (reader.FieldCount == 3 && reader.GetName(2) == "RunningReviews")
                            reviews.Add((reader.GetInt32(0),reader.GetInt32(1),reader.GetInt32(2)));
                        if (reader.FieldCount == 1 && reader.GetName(0) == "Unflagged")
                            unflagged.Add(reader.GetInt32(0));
                        if (reader.FieldCount == 5 && reader.GetName(4) == "remaining")
                            allocations.Add((reader.GetInt32(0), reader.GetInt32(1), reader.GetInt32(2),
                                reader.GetInt32(3), reader.GetInt32(4)));
                        if (reader.FieldCount == 5 && reader.GetName(4) == "PurchaseCost")
                            purchases.Add((reader.GetInt32(0), reader.GetInt32(1), reader.GetInt32(2),
                                reader.GetInt32(3), reader.IsDBNull(4) ? null : reader.GetSqlDecimal(4).Value));
                        if (reader.FieldCount == 4 && reader.GetName(3) == "Balance")
                            balances.Add((reader.GetInt32(0), reader.GetInt32(1),
                                reader.GetSqlDecimal(2).Value, reader.GetSqlDecimal(3).Value));
                        if (reader.FieldCount == 4 && reader.GetName(3) == "Net")
                            Assert.Equal(0m, reader.GetSqlDecimal(3).Value);
                    }
                    Record(new { end = true });
                } while (await reader.NextResultAsync());
                Record(new { reader.RecordsAffected });
            }
            catch (SqlException e) when (e.Number == 8672 && sql.StartsWith("MERGE MergeTickets"))
            {
                foreach (SqlError error in e.Errors)
                    Record(new { error.Number, error.Class, error.State, error.Message });
            }
            catch (SqlException e) when (e.Number == 8115 && sql.Contains("OverflowValue"))
            {
                foreach (SqlError error in e.Errors)
                    Record(new { error.Number, error.Class, error.State, error.Message });
            }
        }
        Assert.Equal(new[] { 1, 2 }, sets["in_set"]);
        Assert.Equal(sets["in_set"], sets["any_set"]);
        Assert.Equal(sets["in_set"], sets["left_id"]);
        Assert.Empty(sets["anti_set"]);
        Assert.Equal(new[] { 1, 2 }, sets["survivor"]);
        Assert.Equal(new[] { 1, 1, 2, 2, 3, 4 }, sets["pulse_id"]);
        Assert.Equal(new[] { 3, 1, 2, 4 }, sets["time_order"]);
        Assert.Equal(new[] { 1, 2, 3 }, sets["empty_all"]);
        Assert.Equal(new[] { (1,2,2), (2,1,3) }, reviews);
        Assert.Equal(new[] { 3 }, unflagged);
        Assert.Equal(new[] {
            (7, 10, 125.125m, 125.125m), (7, 14, -25.125m, 100m),
            (8, 11, -125.125m, -125.125m), (8, 15, 25.125m, -100m)
        }, balances);
        Assert.Equal(new (int,int,int,int,decimal?)[] {
            (4,48,41,7,7.875m), (5,9,12,0,0m), (6,9,0,9,null), (8,54,8,46,0.575m)
        }, purchases);
        Assert.Equal(new[] {
            (11,10,9,9,0), (11,20,3,3,0), (12,10,4,2,2), (12,30,1,0,1)
        }, allocations);
        Assert.Equal(3, numericRows);
        Assert.True(caughtAbs);
        return events;
    }

    private static async Task ScalarCardinality(SqlConnection conn, List<string> events)
    {
        await Execute(conn, @"CREATE TABLE ScalarRates(k INT, rate DECIMAL(28,8));
            INSERT ScalarRates VALUES(1,123.45678901),(2,NULL),(2,42),(3,NULL);
            CREATE TABLE ScalarTotals(k INT PRIMARY KEY, rate DECIMAL(28,8));
            INSERT ScalarTotals VALUES(1,10),(2,20)");
        await using var cmd = new SqlCommand(
            "SELECT (SELECT rate FROM ScalarRates WHERE k=@k) AS rate", conn);
        var key = cmd.Parameters.Add("@k", System.Data.SqlDbType.Int);
        foreach (int k in new[] { 1, 2, 0, 3, 2, 1 })
        {
            key.Value = k;
            if (k == 2)
            {
                var error = await Assert.ThrowsAsync<SqlException>(() => cmd.ExecuteScalarAsync());
                Assert.Equal(512, error.Number);
                events.Add($"scalar {k} {error.Number} {error.Class} {error.State}");
                continue;
            }
            await using var reader = await cmd.ExecuteReaderAsync();
            Assert.True(await reader.ReadAsync());
            if (k == 1) Assert.Equal(123.45678901m, reader.GetDecimal(0));
            else Assert.True(reader.IsDBNull(0));
            var col = reader.GetColumnSchema()[0];
            events.Add(JsonSerializer.Serialize(new { k, col.DataTypeName, col.NumericPrecision,
                col.NumericScale, col.AllowDBNull, value = Cell(reader, 0) }));
            Assert.False(await reader.ReadAsync());
        }
        var failed = await Assert.ThrowsAsync<SqlException>(() => Execute(conn,
            "UPDATE ScalarTotals SET rate=(SELECT r.rate FROM ScalarRates r WHERE r.k=ScalarTotals.k)"));
        Assert.Equal(512, failed.Number);
        events.Add($"scalar update {failed.Number} {failed.Class} {failed.State}");
        await using var check = new SqlCommand(
            "SELECT k,rate,@@TRANCOUNT,XACT_STATE() FROM ScalarTotals ORDER BY k", conn);
        await using var rows = await check.ExecuteReaderAsync();
        for (int k = 1; k <= 2; k++)
        {
            Assert.True(await rows.ReadAsync());
            Assert.Equal(k, rows.GetInt32(0));
            Assert.Equal(10m * k, rows.GetDecimal(1));
            Assert.Equal(0, Convert.ToInt32(rows.GetValue(2)));
            Assert.Equal(1, Convert.ToInt32(rows.GetValue(3)));
        }
        Assert.False(await rows.ReadAsync());
        await rows.CloseAsync();
        Assert.Equal("[[0,0]]", (await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS d,XACT_STATE() AS s")).Rows);
    }

    private static async Task CatalogScope(SqlConnection conn)
    {
        await Execute(conn, "CREATE SCHEMA isolated");
        await Execute(conn, "CREATE SCHEMA isolated__part");
        await Execute(conn, "CREATE TABLE isolated.part__items(v int)");
        await Execute(conn, "CREATE TABLE isolated__part.items(v int)");
        await Execute(conn, "CREATE TABLE dbo.[a.b](v int)");
        await Execute(conn, "INSERT isolated.part__items VALUES(11); INSERT isolated__part.items VALUES(22); INSERT [a.b] VALUES(33)");
        await using (var values = new SqlCommand("""
            SELECT x.v,y.v,z.v,OBJECT_ID(N'part__items'),OBJECT_ID(N'isolated.part__items',N'U'),
                   OBJECT_ID(N'[dbo].[a.b]'), PARSENAME(N'[dbo].[a.b]',1)
            FROM isolated.part__items x CROSS JOIN isolated__part.items y CROSS JOIN [a.b] z
            """, conn))
        await using (var rows = await values.ExecuteReaderAsync())
        {
            Assert.True(await rows.ReadAsync());
            Assert.Equal(11, rows.GetInt32(0));
            Assert.Equal(22, rows.GetInt32(1));
            Assert.Equal(33, rows.GetInt32(2));
            Assert.True(rows.IsDBNull(3));
            Assert.NotEqual(rows.GetInt32(4), rows.GetInt32(5));
            Assert.Equal("a.b", rows.GetString(6));
        }
        await using var lookup = new SqlCommand("SELECT OBJECT_ID(@name, @kind)", conn);
        var name = lookup.Parameters.Add("@name", System.Data.SqlDbType.NVarChar, 128);
        var kind = lookup.Parameters.Add("@kind", System.Data.SqlDbType.NVarChar, 2);
        name.Value = "tempdb..#ScopeProbe";
        kind.Value = "U";
        await lookup.PrepareAsync();
        for (int i=0; i<2; i++)
        {
            Assert.Equal(DBNull.Value, await lookup.ExecuteScalarAsync());
            await Execute(conn, "CREATE TABLE #ScopeProbe(k INT)");
            var current = Assert.IsType<int>(await lookup.ExecuteScalarAsync());
            await using var literal = new SqlCommand("SELECT OBJECT_ID('tempdb..#ScopeProbe','U')", conn);
            Assert.Equal(current, await literal.ExecuteScalarAsync());
            kind.Value = "V";
            Assert.Equal(DBNull.Value, await lookup.ExecuteScalarAsync());
            kind.Value = "U";
            await Execute(conn, "DROP TABLE #ScopeProbe");
        }
        await Execute(conn, "CREATE TABLE #ScopeProbe(k INT); INSERT INTO #ScopeProbe VALUES(7)");
        var before = Assert.IsType<int>(await lookup.ExecuteScalarAsync());
        await Execute(conn, "BEGIN TRAN; SAVE TRAN prior; DROP TABLE #ScopeProbe");
        await Execute(conn, "CREATE TABLE #ScopeProbe(replacement NVARCHAR(2))");
        Assert.NotEqual(before, Assert.IsType<int>(await lookup.ExecuteScalarAsync()));
        await Execute(conn, "ROLLBACK TRAN prior");
        Assert.Equal(before, await lookup.ExecuteScalarAsync());
        await using var read = new SqlCommand("SELECT k FROM #ScopeProbe", conn);
        Assert.Equal(7, await read.ExecuteScalarAsync());
        await Execute(conn, "DROP TABLE #ScopeProbe; ROLLBACK");
        Assert.Equal(before, await lookup.ExecuteScalarAsync());
        Assert.Equal(7, await read.ExecuteScalarAsync());
        await Execute(conn, "BEGIN TRAN; DROP TABLE #ScopeProbe; COMMIT");
        Assert.Equal(DBNull.Value, await lookup.ExecuteScalarAsync());
    }

    // Counters are database-local. Compare exact tokens within each server.
    private static async Task CheckRowVersions(SqlConnection conn, List<string> events)
    {
        await Execute(conn, @"CREATE TABLE StampProbe(k INT PRIMARY KEY);
            INSERT StampProbe VALUES(1),(2);
            ALTER TABLE StampProbe ADD rv ROWVERSION NOT NULL");
        async Task<byte[]> Stamp(string sql)
        {
            await using var cmd = new SqlCommand(sql, conn);
            var token = Assert.IsType<byte[]>(await cmd.ExecuteScalarAsync());
            Assert.Equal(8, token.Length);
            return token;
        }

        var first = await Stamp("SELECT rv FROM StampProbe WHERE k=1");
        var second = await Stamp("SELECT rv FROM StampProbe WHERE k=2");
        foreach (var copy in new[] { "StampReplica", "#StampReplica" })
        {
            await Execute(conn, $"SELECT k,rv INTO {copy} FROM StampProbe");
            Assert.Equal(first, await Stamp($"SELECT rv FROM {copy} WHERE k=1"));
            Assert.Equal(second, await Stamp($"SELECT rv FROM {copy} WHERE k=2"));
            await Execute(conn, $"UPDATE {copy} SET k=k WHERE k=1");
            Assert.NotEqual(first, await Stamp($"SELECT rv FROM {copy} WHERE k=1"));
            Assert.Equal(second, await Stamp($"SELECT rv FROM {copy} WHERE k=2"));
            Assert.Equal(first, await Stamp("SELECT rv FROM StampProbe WHERE k=1"));
        }
        Assert.NotEqual(first, second);
        var third = await Stamp("INSERT StampProbe(k) OUTPUT inserted.rv VALUES(3)");
        Assert.NotEqual(second, third);
        Assert.Equal(third, await Stamp("SELECT rv FROM StampProbe WHERE k=3"));
        byte[] updated;
        await using (var cmd = new SqlCommand(
            "UPDATE StampProbe SET k=k OUTPUT deleted.rv,inserted.rv WHERE k=3", conn))
        await using (var rows = await cmd.ExecuteReaderAsync())
        {
            Assert.True(await rows.ReadAsync());
            Assert.Equal(third, rows.GetFieldValue<byte[]>(0));
            updated = rows.GetFieldValue<byte[]>(1);
            Assert.NotEqual(third, updated);
            Assert.False(await rows.ReadAsync());
        }
        Assert.Equal(updated, await Stamp("SELECT rv FROM StampProbe WHERE k=3"));
        Assert.Equal(first, await Stamp("SELECT rv FROM StampProbe WHERE k=1"));

        foreach (bool savepoint in new[] { false, true })
        {
            await Execute(conn, savepoint ? "BEGIN TRAN; SAVE TRAN beforeStamp" : "BEGIN TRAN");
            var discarded = await Stamp("UPDATE StampProbe SET k=k OUTPUT inserted.rv WHERE k=3");
            Assert.NotEqual(updated, discarded);
            await Execute(conn, savepoint ? "ROLLBACK TRAN beforeStamp; COMMIT" : "ROLLBACK");
            Assert.Equal(updated, await Stamp("SELECT rv FROM StampProbe WHERE k=3"));
            var next = await Stamp("UPDATE StampProbe SET k=k OUTPUT inserted.rv WHERE k=3");
            Assert.NotEqual(updated, next);
            events.Add(JsonSerializer.Serialize(new {
                rowversionRollback = savepoint ? "savepoint" : "transaction",
                reused = discarded.SequenceEqual(next)
            }));
            updated = next;
        }
    }

    private static async Task CopyIdentity(SqlConnection conn, List<string> events)
    {
        await Execute(conn, @"CREATE TABLE SeedSource(k INT IDENTITY(10,3) PRIMARY KEY,v INT);
            INSERT SeedSource(v) VALUES(1),(2),(3)");
        foreach (var (name, projection, filter) in new[] {
            ("RenamedSeed","a.v,a.k AS n",""),
            ("FilteredSeed","a.*","WHERE a.v<3"),
            ("EmptySeed","*","WHERE 1=0"),
            ("#SessionSeed","a.v,a.k AS n","")
        })
        {
            await Execute(conn, $"SELECT {projection} INTO {name} FROM SeedSource a {filter}");
            var key = projection.Contains("AS n") ? "n" : "k";
            await using var insert = new SqlCommand(
                $"INSERT {name}(v) OUTPUT inserted.{key} VALUES(4)", conn);
            var next = Assert.IsType<int>(await insert.ExecuteScalarAsync());
            events.Add(JsonSerializer.Serialize(new { copy = name, next }));
        }
        await Execute(conn, @"SELECT k AS firstId,k AS otherId INTO RepeatedSeed FROM SeedSource;
            INSERT RepeatedSeed VALUES(1,1);
            SELECT a.k AS n INTO JoinedSeed FROM SeedSource a JOIN SeedSource b ON a.k=b.k;
            INSERT JoinedSeed VALUES(1);
            SELECT k AS n INTO UnionSeed FROM SeedSource UNION ALL SELECT 9;
            INSERT UnionSeed VALUES(1)");
    }

    private static async Task OuterJoinLayout(SqlConnection conn, List<string> events)
    {
        await Execute(conn, @"CREATE TABLE WireWidths(k INT NOT NULL, t TINYINT NOT NULL,
            b BIT NOT NULL, s SMALLINT NOT NULL, n BIGINT NOT NULL, r REAL NOT NULL,
            f FLOAT NOT NULL, m MONEY NOT NULL, sm SMALLMONEY NOT NULL,
            d DATETIME NOT NULL, sd SMALLDATETIME NOT NULL);
            INSERT WireWidths VALUES(7,255,1,-123,-9007199254740993,1.5,-2.5,
                -1234567.1250,123.1250,'2024-02-29T12:34:56','2024-02-29T12:34:00')");
        object[] expected = { 7, (byte)255, true, (short)-123, -9007199254740993L,
            1.5f, -2.5d, -1234567.1250m, 123.1250m,
            new DateTime(2024,2,29,12,34,56), new DateTime(2024,2,29,12,34,0) };
        foreach (int offset in new[] { 0, 1 })
        {
            await using var cmd = new SqlCommand($@"SELECT a.*, b.* FROM WireWidths a
                LEFT JOIN WireWidths b ON a.k=b.k+{offset}", conn);
            await using var reader = await cmd.ExecuteReaderAsync();
            var schema = reader.GetColumnSchema();
            Assert.Equal(2 * expected.Length, schema.Count);
            Assert.True(await reader.ReadAsync());
            for (int i = 0; i < schema.Count; i++)
            {
                var col = schema[i];
                bool right = i >= expected.Length;
                Assert.Equal(right, col.AllowDBNull);
                object value = reader.GetValue(i);
                Assert.Equal(right && offset != 0 ? DBNull.Value : expected[i % expected.Length], value);
                events.Add(JsonSerializer.Serialize(new {
                    offset, i, col.ColumnName, col.DataTypeName, col.AllowDBNull, value
                }));
            }
            Assert.False(await reader.ReadAsync());
        }
    }

    private static async Task AddedIdentity(SqlConnection conn, List<string> events)
    {
        await Execute(conn, @"CREATE TABLE AddSeed(v INT);
            INSERT AddSeed VALUES(1),(2),(3);
            DELETE AddSeed WHERE v=2;
            ALTER TABLE AddSeed ADD k INT IDENTITY(30,-3)");
        // The association with preexisting rows is unspecified. Compare the
        // sorted set of values and the next allocation independently.
        await using (var insert = new SqlCommand("INSERT AddSeed(v) OUTPUT inserted.k VALUES(4)", conn))
            Assert.Equal(24, Assert.IsType<int>(await insert.ExecuteScalarAsync()));
        foreach (string query in new[] { "SELECT k FROM AddSeed ORDER BY k", "SELECT * FROM AddSeed ORDER BY k" })
        {
            await using var cmd = new SqlCommand(query, conn);
            await using var reader = await cmd.ExecuteReaderAsync();
            var index = reader.GetOrdinal("k");
            var column = reader.GetColumnSchema()[index];
            Assert.True(column.IsIdentity);
            Assert.False(column.AllowDBNull);
            var values = new List<int>();
            while (await reader.ReadAsync()) values.Add(reader.GetInt32(index));
            Assert.Equal(new[] { 24, 27, 30 }, values);
            events.Add(JsonSerializer.Serialize(new {
                query, column.DataTypeName, column.IsIdentity, column.AllowDBNull, values
            }));
        }
        foreach (string ddl in new[] {
            "CREATE TABLE BadIdentity(a INT IDENTITY NULL)",
            "CREATE TABLE BadIdentity(a INT IDENTITY,b INT IDENTITY)",
            "CREATE TABLE BadIdentity(a DECIMAL(5,2) IDENTITY)"
        })
        {
            var error = await Assert.ThrowsAsync<SqlException>(() => Execute(conn, ddl));
            events.Add(JsonSerializer.Serialize(new { ddl, error.Number, error.Class, error.State }));
        }
    }

    private static async Task OutputAssignments(SqlConnection conn, List<string> events)
    {
        await Execute(conn, @"CREATE TABLE OutputKeys(n INT);
            CREATE TABLE CapturedKeys(seq INT IDENTITY(10,3), n INT, label NVARCHAR(4));
            INSERT OutputKeys OUTPUT inserted.n,N'ins' INTO CapturedKeys VALUES(1),(2);
            UPDATE OutputKeys SET n=5 OUTPUT deleted.n,N'upd' INTO CapturedKeys(n,label) WHERE n=1;
            DELETE OutputKeys OUTPUT deleted.n,N'del' INTO CapturedKeys(n,label) WHERE n=2;
            MERGE OutputKeys AS t USING (VALUES(5)) AS s(n) ON t.n=s.n
                WHEN MATCHED THEN UPDATE SET n=6 OUTPUT inserted.n,N'mrg' INTO CapturedKeys(n,label);
            INSERT CapturedKeys(n,label) VALUES(7,N'dir');");
        // OUTPUT does not guarantee the order of source rows inside a statement.
        await using (var keys = new SqlCommand("SELECT seq,label FROM CapturedKeys ORDER BY seq", conn))
        await using (var reader = await keys.ExecuteReaderAsync())
        {
            var actual = new List<(int, string)>();
            while (await reader.ReadAsync()) actual.Add((reader.GetInt32(0), reader.GetString(1)));
            Assert.Equal(new[] { (10,"ins"), (13,"ins"), (16,"upd"), (19,"del"), (22,"mrg"), (25,"dir") }, actual);
        }
        await using (var explicitIdentity = new SqlCommand(@"CREATE TABLE ExplicitKeys(id INT IDENTITY(50,5), v INT);
            SET IDENTITY_INSERT ExplicitKeys ON;
            INSERT ExplicitKeys(id,v) OUTPUT inserted.id,N'exp' INTO CapturedKeys(n,label) VALUES(88,8);
            SELECT CAST(SCOPE_IDENTITY() AS INT),CAST(@@IDENTITY AS INT);
            SET IDENTITY_INSERT ExplicitKeys OFF;", conn))
        await using (var result = await explicitIdentity.ExecuteReaderAsync())
        {
            Assert.True(await result.ReadAsync());
            events.Add(JsonSerializer.Serialize(new {
                scopeIdentity = result.IsDBNull(0) ? (int?)null : result.GetInt32(0),
                connectionIdentity = result.IsDBNull(1) ? (int?)null : result.GetInt32(1)
            }));
            Assert.False(await result.NextResultAsync());
        }
        await Execute(conn, "CREATE TABLE #SourceValues(v INT)");
        await Execute(conn, "CREATE TABLE #AuditValues(v TINYINT)");
        const string insert = "INSERT INTO #SourceValues OUTPUT inserted.v INTO #AuditValues(v) VALUES";
        var failure = await Assert.ThrowsAsync<SqlException>(() => Execute(conn, insert + "(42),(256)"));
        events.Add($"output-overflow {failure.Number} {failure.Class} {failure.State}");
        foreach (string name in new[] { "#SourceValues", "#AuditValues" })
        {
            await using var count = new SqlCommand($"SELECT COUNT(*) FROM {name}", conn);
            Assert.Equal(0, await count.ExecuteScalarAsync());
        }
        await Execute(conn, insert + "(255)");
        await using var value = new SqlCommand("SELECT v FROM #AuditValues", conn);
        Assert.Equal((byte)255, await value.ExecuteScalarAsync());
    }

    private static async Task OutputAccess(SqlConnection conn, List<string> events)
    {
        await Execute(conn, "CREATE TABLE OutputSource(k INT); CREATE TABLE OutputSink(k INT); CREATE TABLE ImageLog(k INT)");
        await Execute(conn, "INSERT OutputSource VALUES(1),(2); CREATE USER capture_user WITHOUT LOGIN; GRANT INSERT ON OutputSource TO capture_user");
        async Task Denied(string sql, int number)
        {
            var error = await Assert.ThrowsAsync<SqlException>(() => Execute(conn, sql));
            Assert.Equal(number, error.Number);
            events.Add($"output-access {error.Number} {error.Class} {error.State}");
        }
        await Execute(conn, "EXECUTE AS USER='capture_user'");
        try
        {
            await Denied("INSERT OutputSource OUTPUT inserted.k VALUES(9)", 229);
            await Denied("INSERT OutputSource OUTPUT 1 INTO OutputSink VALUES(9)", 229);
        }
        finally
        {
            await Execute(conn, "REVERT");
        }
        await Execute(conn, @"CREATE TRIGGER RecordImages ON OutputSource AFTER INSERT,UPDATE,DELETE AS BEGIN
            INSERT ImageLog SELECT k FROM inserted; INSERT ImageLog SELECT -k FROM deleted; END");
        await Denied("UPDATE OutputSource SET k=99 OUTPUT deleted.k", 334);
        await Denied("DELETE ImageLog OUTPUT deleted.k INTO OutputSource WHERE k=99", 331);
        await Execute(conn, @"INSERT OutputSource OUTPUT inserted.k INTO OutputSink VALUES(3),(4);
            UPDATE OutputSource SET k=k+10 OUTPUT inserted.k-deleted.k INTO OutputSink WHERE k=1;
            DELETE OutputSource OUTPUT -deleted.k INTO OutputSink WHERE k=2;");
        foreach (var (table, expected) in new[] {
            ("OutputSource", new[] { 3,4,11 }),
            ("OutputSink", new[] { -2,3,4,10 }),
            ("ImageLog", new[] { -2,-1,3,4,11 })
        })
        {
            await using var query = new SqlCommand($"SELECT k FROM {table} ORDER BY k", conn);
            await using var reader = await query.ExecuteReaderAsync();
            var values = new List<int>();
            while (await reader.ReadAsync()) values.Add(reader.GetInt32(0));
            events.Add(JsonSerializer.Serialize(new { table, values }));
            Assert.Equal(expected, values);
        }
    }

    private static async Task ProcedureAssignments(SqlConnection conn, List<string> events)
    {
        await Execute(conn, "CREATE TABLE BatchItems(id INT IDENTITY(10,3), n TINYINT, label NVARCHAR(3))");
        await Execute(conn, "CREATE PROCEDURE SupplyRows AS BEGIN SELECT 1,N'one'; SELECT '2',N'two'; END");
        await Execute(conn, "CREATE PROCEDURE ExtraField AS BEGIN SELECT 3,N'abc'; SELECT 4,N'def',5; END");
        await Execute(conn, "INSERT BatchItems(n,label) EXEC SupplyRows");
        foreach (var statement in new[] {
            "INSERT BatchItems(n,label) EXEC ExtraField",
            "INSERT BatchItems(n,label) OUTPUT inserted.n EXEC SupplyRows",
            "UPDATE BatchItems SET n=3 OUTPUT SUM(inserted.n)"
        })
        {
            var failure = await Assert.ThrowsAsync<SqlException>(() => Execute(conn, statement));
            events.Add($"procedure-assignment {failure.Number} {failure.Class} {failure.State}");
        }
        await using var query = new SqlCommand("SELECT id,n,label FROM BatchItems ORDER BY id", conn);
        await using var reader = await query.ExecuteReaderAsync();
        foreach (var (id, n, label) in new[] { (10, (byte)1, "one"), (13, (byte)2, "two") })
        {
            Assert.True(await reader.ReadAsync());
            Assert.Equal(id, reader.GetInt32(0));
            Assert.Equal(n, reader.GetByte(1));
            Assert.Equal(label, reader.GetString(2));
        }
        Assert.False(await reader.ReadAsync());
    }

    private static async Task TriggerAtomicity(SqlConnection conn)
    {
        await Execute(conn, "CREATE TABLE TriggerSource(id INT PRIMARY KEY, v INT)");
        await Execute(conn, "INSERT INTO TriggerSource VALUES(1,10)");
        await Execute(conn, "CREATE TABLE TriggerAudit(v INT)");
        await Execute(conn, "CREATE TRIGGER LogMutation ON TriggerSource AFTER INSERT, UPDATE, DELETE AS INSERT INTO TriggerAudit VALUES(1)");
        foreach (var mutation in new[] {
            "UPDATE TriggerSource SET v=20 WHERE id=1",
            "DELETE FROM TriggerSource WHERE id=1",
            "INSERT INTO TriggerSource VALUES(2,30)"
        })
        {
            await Execute(conn, "BEGIN TRAN");
            try
            {
                await Execute(conn, mutation);
                await using var count = new SqlCommand("SELECT COUNT(*) FROM TriggerAudit", conn);
                Assert.Equal(1, await count.ExecuteScalarAsync());
            }
            finally
            {
                await Execute(conn, "ROLLBACK");
            }
            await using var check = new SqlCommand("SELECT id,v FROM TriggerSource; SELECT COUNT(*) FROM TriggerAudit", conn);
            await using var rows = await check.ExecuteReaderAsync();
            Assert.True(await rows.ReadAsync());
            Assert.Equal(1, rows.GetInt32(0));
            Assert.Equal(10, rows.GetInt32(1));
            Assert.False(await rows.ReadAsync());
            Assert.True(await rows.NextResultAsync());
            Assert.True(await rows.ReadAsync());
            Assert.Equal(0, rows.GetInt32(0));
        }
    }

    private static async Task<List<string>> Run(string connection, bool reference)
    {
        var db = "TypedOracle_" + Guid.NewGuid().ToString("N");
        await using var master = new SqlConnection(connection);
        await master.OpenAsync();
        if (reference) await VerifyReference(master);
        await Execute(master, $"CREATE DATABASE [{db}]");
        try
        {
            var settings = new SqlConnectionStringBuilder(connection) { InitialCatalog = db, Pooling = false };
            await using var conn = new SqlConnection(settings.ConnectionString);
            await conn.OpenAsync();
            var events = await Capture(conn);
            await OeeAcrossSchemaChanges(conn,events);
            await GroupingCampaign(conn, events);
            await ScalarCardinality(conn, events);
            await OffsetKeys(conn,events);
            await RpcArgumentCampaign(conn, events);
            await BulkTransaction(conn, events);
            await BulkIdentity(conn, events);
            await TriggerAtomicity(conn);
            await OutputAssignments(conn, events);
            await CheckRowVersions(conn, events);
            await CopyIdentity(conn, events);
            await AddedIdentity(conn, events);
            await OuterJoinLayout(conn, events);
            await OutputAccess(conn, events);
            await ProcedureAssignments(conn, events);
            await CatalogScope(conn);
            await AlterStorage(conn, contenderConnection: settings.ConnectionString, events);
            await AlterKeys(conn, events);
            await AlterConstraints(conn, events);
            await AlterWidthAndDate(conn, events);
            await AlterLegality(conn, events);
            await FifoCost(conn, events);
            await GuidOrdering(conn, events);
            await DecimalLengths(conn, events);
            await TextKeyCampaign(conn, events);
            await QuantifierCampaign(conn, events);
            await using var contender = new SqlConnection(settings.ConnectionString);
            await contender.OpenAsync();
            await ContendedWrite(conn,contender,events);
            return events;
        }
        finally
        {
            // Closing a non-pooled socket can precede server-side session cleanup.
            for (int attempt = 0; ; attempt++)
            {
                try
                {
                    await Execute(master, $"DROP DATABASE [{db}]");
                    break;
                }
                catch (SqlException e) when (e.Number == 3702 && attempt < 5)
                {
                    await Task.Delay(50 << attempt);
                }
            }
        }
    }

    private static async Task VerifyReference(SqlConnection conn)
    {
        await using var version = new SqlCommand("SELECT CAST(SERVERPROPERTY('ProductMajorVersion') AS INT)", conn);
        int expected = Environment.GetEnvironmentVariable("MSSQL_ORACLE_VERSION") switch
        {
            "2016" => 13, "2017" => 14, "2019" => 15, "2022" => 16, "2025" => 17,
            _ => throw new InvalidOperationException("Specify the SQL Server reference release. Azure requires a separate database fixture.")
        };
        Assert.Equal(expected, (int)(await version.ExecuteScalarAsync())!);
    }

    private string? ReferenceConnection()
    {
        var address = Environment.GetEnvironmentVariable("MSSQL_ORACLE_TYPED_ADDR");
        if (string.IsNullOrEmpty(address))
        {
            Assert.NotEqual("1", Environment.GetEnvironmentVariable("MSSQL_ORACLE_REQUIRED"));
            log.WriteLine("Local driver checks only. No live reference.");
            return null;
        }
        return new SqlConnectionStringBuilder {
            DataSource = address, UserID = "sa", InitialCatalog = "master", Pooling = false,
            Password = Environment.GetEnvironmentVariable("MSSQL_ORACLE_PASSWORD") ?? throw new InvalidOperationException("Missing oracle password"),
            TrustServerCertificate = true
        }.ConnectionString;
    }

    [Fact]
    public async Task OrderedWorkloads()
    {
        var actual = await Run(fx.ConnectionString(encrypt:false,pooling:false), false);
        if (ReferenceConnection() is string reference)
        {
            var expected = await Run(reference,true);
            if (!expected.SequenceEqual(actual))
            {
                for (var i = 0; i < Math.Max(expected.Count, actual.Count); i++)
                    if (expected.ElementAtOrDefault(i) != actual.ElementAtOrDefault(i))
                        log.WriteLine($"Event {i}\nSQL Server {expected.ElementAtOrDefault(i)}\nPocketTSQL {actual.ElementAtOrDefault(i)}");
            }
            Assert.Equal(expected, actual);
        }
        Assert.Contains(actual, e => e.Contains("[null,\"NULL\",\"x  \",\"00FF\"]"));
        Assert.Contains(actual, e => e.Contains("\"Number\":8115"));
        Assert.Contains(actual, e => e.StartsWith("{\"row\":[1,28800,4200,24600,"));
        Assert.Contains("{\"row\":[1,31]}", actual);
        Assert.Contains("{\"row\":[2,32]}", actual);
        Assert.Contains("{\"row\":[3,33]}", actual);
        Assert.Contains("{\"row\":[3,\"up\"]}", actual);
        Assert.Contains("{\"row\":[1,16,5,15,\"UPDATE\"]}", actual);
        Assert.Contains("{\"row\":[2,30,2]}", actual);
        Assert.Contains("{\"row\":[2,40,1]}", actual);
        Assert.Contains("{\"row\":[16,1]}", actual);
        Assert.Contains(actual, entry => entry.Contains("\"Number\":8672"));
        Assert.Contains("{\"row\":[1,4,0,2,null,77]}", actual);
        Assert.Contains("{\"row\":[2,4,1,1,10,11]}", actual);
        Assert.Contains("{\"row\":[3,4,1,0,20,null]}", actual);
        Assert.Equal(2, actual.Count(entry => entry == "{\"row\":[10,1,\"ok\"]}"));
        Assert.Contains("{\"row\":[6,21]}", actual);
        Assert.Contains("{\"row\":[10,3,126]}", actual);
        Assert.Contains("{\"row\":[20,2,84]}", actual);
        Assert.Contains("{\"row\":[30,1,42]}", actual);
        Assert.Equal(2, actual.Count(entry => entry == "{\"row\":[20,20]}"));
        Assert.Contains("{\"row\":[11,40,8]}", actual);
        Assert.Contains("{\"row\":[8,40,8]}", actual);
        Assert.Contains("{\"row\":[8,8]}", actual);
        Assert.Contains("{\"row\":[\"FK_KeyChild\",\"IX_KeyParent\",1,3,3]}", actual);
        Assert.Contains("{\"row\":[\"FK_KeyChild\",\"IX_KeyParent\",2,2,2]}", actual);
        Assert.Contains("{\"row\":[12,null,30]}", actual);
        Assert.DoesNotContain("{\"row\":[11,20,30]}", actual);
        Assert.Contains("{\"row\":[0,351]}",actual);
        Assert.Contains("{\"row\":[1,1,2]}", actual);
        Assert.Contains(actual, e => e.StartsWith("{\"row\":[0,1,4,"));
        Assert.Equal(2,actual.Count(e => e == "{\"row\":[1]}"));
    }
}
