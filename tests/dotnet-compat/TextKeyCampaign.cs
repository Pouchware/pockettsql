using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task TextKeyCampaign(SqlConnection conn, List<string> events)
    {
        await using (var cmd = new SqlCommand("""
            SELECT SUBSTRING(CAST('abc' AS CHAR(9)),1,2),
                   SUBSTRING(0xAA00FF,2,2),
                   SUBSTRING(N'😀x' COLLATE Latin1_General_100_CI_AS_SC,1,1),
                   SUBSTRING(CAST(N'abc' AS NVARCHAR(MAX)),2,2),
                   LEFT(0x804142,2),
                   RIGHT(N'a😀 ' COLLATE Latin1_General_100_CI_AS_SC,2),
                   LEFT(CAST('abc' AS VARCHAR(MAX)),1)
            """, conn))
        {
            await using var reader = await cmd.ExecuteReaderAsync();
            var columns = reader.GetColumnSchema().Select(c => new { c.DataTypeName, c.ColumnSize }).ToArray();
            Assert.Equal(new[] { "varchar", "varbinary", "nvarchar", "nvarchar", "varchar", "nvarchar", "varchar" },
                         columns.Select(c => c.DataTypeName));
            Assert.All(columns.Take(3), c => Assert.Equal(2, c.ColumnSize));
            Assert.True(await reader.ReadAsync());
            Assert.Equal("ab", reader.GetString(0));
            Assert.Equal(new byte[] { 0, 255 }, reader.GetFieldValue<byte[]>(1));
            Assert.Equal("😀", reader.GetString(2));
            Assert.Equal("bc", reader.GetString(3));
            Assert.Equal("€A", reader.GetString(4));
            Assert.Equal("😀 ", reader.GetString(5));
            Assert.Equal("a", reader.GetString(6));
            Assert.Equal(2, columns[4].ColumnSize);
            Assert.Equal(4, columns[5].ColumnSize);
            events.Add(JsonSerializer.Serialize(new { columns }));
            Assert.False(await reader.ReadAsync());
        }
        await using (var cmd = new SqlCommand("""
            SELECT REPLICATE('abc',3000), REPLICATE(N'abc',3000), SPACE(9000),
                   REPLICATE(CAST(N'x' AS NVARCHAR(MAX)),100001), REPLICATE(0x4142,2),
                   REPLICATE(N'abc',2), SPACE(3)
            """, conn))
        {
            await using var reader = await cmd.ExecuteReaderAsync();
            var columns = reader.GetColumnSchema().Select(c => new { c.DataTypeName, c.ColumnSize }).ToArray();
            Assert.Equal(new[] { "varchar","nvarchar","varchar","nvarchar","varchar","nvarchar","varchar" },
                columns.Select(c => c.DataTypeName));
            Assert.Equal(new int?[] { 8000,4000,8000,4,6,3 },
                columns.Where((_,i) => i != 3).Select(c => c.ColumnSize));
            Assert.True(await reader.ReadAsync());
            var values = Enumerable.Range(0, reader.FieldCount).Select(reader.GetString).ToArray();
            Assert.Equal(new[] { string.Concat(Enumerable.Repeat("abc",2666)),
                string.Concat(Enumerable.Repeat("abc",1333)), new string(' ',8000),
                new string('x',100001), "ABAB", "abcabc", "   " }, values);
            events.Add(JsonSerializer.Serialize(new { columns }));
            Assert.False(await reader.ReadAsync());
        }
        await using (var cmd = new SqlCommand("""
            SELECT STUFF('abc',2,1,'xyz'), STUFF(N'abc',2,1,NULL),
                   STUFF(0x414243,2,1,0x44), STUFF('abc',1,3,NULL),
                   STUFF('abc',4,0,'x'), STUFF(N'😀x' COLLATE Latin1_General_100_CI_AS_SC,2,1,N'z')
            """, conn))
        {
            await using var reader = await cmd.ExecuteReaderAsync();
            var columns = reader.GetColumnSchema().Select(c => new { c.DataTypeName, c.ColumnSize }).ToArray();
            Assert.Equal(new[] { "varchar","nvarchar","varchar","varchar","varchar","nvarchar" },
                columns.Select(c => c.DataTypeName));
            Assert.Equal(new int?[] { 5,3,3,1,8000,4 }, columns.Select(c => c.ColumnSize));
            Assert.True(await reader.ReadAsync());
            var values = Enumerable.Range(0, reader.FieldCount).Select(i => reader.IsDBNull(i) ? null : reader.GetString(i)).ToArray();
            Assert.Equal(new string?[] { "axyzc","ac","ADC","",null,"😀z" }, values);
            events.Add(JsonSerializer.Serialize(new { columns, values }));
            Assert.False(await reader.ReadAsync());
        }
        await using (var cmd = new SqlCommand("""
            SELECT CONCAT('a','b'),CONCAT(N'a',2),CONCAT(NULL,NULL),
                   CONCAT_WS('--','a',NULL,'b'),CONCAT_WS(NULL,'a','b'),
                   CONCAT(0x4142,'x'),CONCAT_WS(',',NULL,'','x'),
                   CONCAT('x',CAST(1 AS DECIMAL(8,2)))
            """, conn))
        {
            await using var reader = await cmd.ExecuteReaderAsync();
            var columns = reader.GetColumnSchema().Select(c => new { c.DataTypeName, c.ColumnSize, c.AllowDBNull }).ToArray();
            Assert.Equal(new int?[] { 2,13,1,6,2,3,4,42 }, columns.Select(c => c.ColumnSize));
            Assert.All(columns, c => Assert.False(c.AllowDBNull));
            Assert.Equal("nvarchar", columns[1].DataTypeName);
            Assert.All(columns.Where((_, i) => i != 1), c => Assert.Equal("varchar", c.DataTypeName));
            Assert.True(await reader.ReadAsync());
            var values = Enumerable.Range(0,reader.FieldCount).Select(reader.GetString).ToArray();
            Assert.Equal(new[] { "ab","a2","","a--b","ab","ABx",",x","x1.00" }, values);
            events.Add(JsonSerializer.Serialize(new { columns, values }));
            Assert.False(await reader.ReadAsync());
        }
        await using (var cmd = new SqlCommand("""
            SELECT CAST(0x804142 AS VARCHAR(2)), CAST(0x410042 AS NVARCHAR(8)),
                   CONVERT(CHAR(6),0x4142,2), CONVERT(VARCHAR(5),0x414243,1),
                   CONVERT(VARCHAR(8),0x4142,NULL), TRY_CONVERT(VARCHAR(8),0x4142,3),
                   CAST(CAST(0x80E9 AS VARCHAR(2)) AS VARBINARY(2))
            """, conn))
        {
            await using var reader = await cmd.ExecuteReaderAsync();
            Assert.True(await reader.ReadAsync());
            var values = Enumerable.Range(0, reader.FieldCount).Select(i => Cell(reader,i)).ToArray();
            Assert.Equal(new object?[] { "€A", "AB", "4142  ", "0x41", null, null, "80E9" }, values);
            events.Add(JsonSerializer.Serialize(new { values }));
            Assert.False(await reader.ReadAsync());
        }
        foreach (var (collation, first, equivalent, other, pattern) in new[] {
            ("SQL_Latin1_General_CP1_CS_AS", "Ab", "Ab  ", "ab", "A%"),
            ("Latin1_General_BIN2", "Ab", "Ab  ", "ab", "A%"),
            ("Turkish_CI_AS", "Işık", "ışık ", "işık", "ıŞ%"),
            ("SQL_Latin1_General_CP1_CI_AI", "café", "CAFE ", "caff", "cafe%"),
            ("SQL_Latin1_General_CP1_CI_AS", "Ab", "ab  ", "áB", "a%")
        })
        {
            await Execute(conn, $"""
                CREATE TABLE TextKeys(id INT PRIMARY KEY, token NVARCHAR(32) COLLATE {collation});
                INSERT TextKeys VALUES(1,N'{first}'),(2,N'{equivalent}'),(3,N'{other}'),(4,NULL);
                """);
            foreach (var hint in new[] { "HASH", "MERGE", "LOOP" })
            {
                await using var cmd = new SqlCommand($"""
                    SELECT a.id,b.id FROM TextKeys a JOIN TextKeys b ON a.token=b.token
                    ORDER BY a.id,b.id OPTION ({hint} JOIN)
                    """, conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                var pairs = new List<int[]>();
                while (await reader.ReadAsync())
                    pairs.Add([reader.GetInt32(0), reader.GetInt32(1)]);
                events.Add(JsonSerializer.Serialize(new { collation, hint, pairs }));
                Assert.Equal(new[] { 1,1,1,2,2,1,2,2,3,3 }, pairs.SelectMany(pair => pair));
            }
            await using (var cmd = new SqlCommand(
                "SELECT id FROM TextKeys WHERE token LIKE @pattern ORDER BY id", conn))
            {
                cmd.Parameters.Add("@pattern", System.Data.SqlDbType.NVarChar,32).Value = pattern;
                await using var reader = await cmd.ExecuteReaderAsync();
                var matches = new List<int>();
                while (await reader.ReadAsync()) matches.Add(reader.GetInt32(0));
                events.Add(JsonSerializer.Serialize(new { collation, pattern, matches }));
                Assert.Equal(new[] { 1,2 }, matches);
            }
            foreach (var sql in new[] {
                $"WITH Tokens(n,k) AS (SELECT * FROM TextKeys) SELECT n FROM Tokens WHERE k=N'{first}' ORDER BY n",
                $"SELECT id FROM TextKeys t WHERE N'{first}' IN (SELECT token FROM TextKeys x WHERE x.id=t.id) ORDER BY id",
                $"SELECT id FROM TextKeys t WHERE N'{first}' = ANY (SELECT token FROM TextKeys x WHERE x.id=t.id) ORDER BY id",
                $"SELECT id FROM TextKeys t WHERE N'{first}' = ALL (SELECT token FROM TextKeys x WHERE x.id=t.id) ORDER BY id"
            })
            {
                await using var cmd = new SqlCommand(sql, conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                var selected = new List<int>();
                while (await reader.ReadAsync()) selected.Add(reader.GetInt32(0));
                events.Add(JsonSerializer.Serialize(new { collation, sql, selected }));
                Assert.Equal(new[] { 1, 2 }, selected);
            }
            foreach (var (id, same) in new[] { (2, true), (3, false) })
            foreach (var reverse in new[] { false, true })
            foreach (var (op, expected) in new[] {
                ("UNION", same ? 1 : 2), ("INTERSECT", same ? 1 : 0),
                ("EXCEPT", same ? 0 : 1), ("UNION ALL", 2)
            })
            {
                var literal = $"SELECT N'{first}' AS k";
                var column = $"SELECT token FROM TextKeys WHERE id={id}";
                var sql = reverse ? $"{column} {op} {literal}" : $"{literal} {op} {column}";
                await using var cmd = new SqlCommand(sql, conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                var count = 0;
                while (await reader.ReadAsync()) count++;
                // The representative of an equivalence class is not guaranteed.
                events.Add(JsonSerializer.Serialize(new { collation, sql, count }));
                Assert.Equal(expected, count);
            }
            await Execute(conn,"DROP TABLE TextKeys");
        }
        foreach (var (collation, needle, source, expected) in new[] {
            ("Turkish_CI_AS", "I", "iı", 2),
            ("Latin1_General_BIN2", "a", "Aa", 2),
            ("Latin1_General_BIN2", "x", "😀x", 3),
            ("SQL_Latin1_General_CP1_CI_AI", "e", "é", 1)
        })
        {
            await using var cmd = new SqlCommand($"""
                SELECT CHARINDEX(@needle, @source COLLATE {collation}),
                       CHARINDEX(@needle, CAST(@source AS NVARCHAR(MAX)) COLLATE {collation})
                """, conn);
            cmd.Parameters.Add("@needle", System.Data.SqlDbType.NVarChar, 8).Value = needle;
            cmd.Parameters.Add("@source", System.Data.SqlDbType.NVarChar, 32).Value = source;
            await using var reader = await cmd.ExecuteReaderAsync();
            Assert.True(await reader.ReadAsync());
            var narrow = reader.GetInt32(0);
            var wide = reader.GetInt64(1);
            events.Add(JsonSerializer.Serialize(new { collation, needle, source, narrow, wide }));
            Assert.Equal(expected, narrow);
            Assert.Equal((long)expected, wide);
            Assert.False(await reader.ReadAsync());
        }
        await using (var cmd = new SqlCommand("""
            SELECT REPLACE(@source COLLATE Turkish_CI_AS,N'I',N'x'),
                   REPLACE(@source COLLATE Latin1_General_BIN2,N'I',N'x'),
                   REPLACE(CAST(REPLICATE(N'a',3000) AS NVARCHAR(3000)),N'a',N'bb'),
                   REPLACE(CAST(REPLICATE(N'a',3000) AS NVARCHAR(MAX)),N'a',N'bb'),
                   REPLACE('abc','a',N'ç')
            """, conn))
        {
            cmd.Parameters.Add("@source", System.Data.SqlDbType.NVarChar, 20).Value = "Iıiİ ";
            await using var reader = await cmd.ExecuteReaderAsync();
            Assert.True(await reader.ReadAsync());
            var columns = reader.GetColumnSchema().Select(c => new { c.DataTypeName, c.ColumnSize }).ToArray();
            var values = Enumerable.Range(0, reader.FieldCount).Select(reader.GetString).ToArray();
            Assert.Equal(new[] { "xxiİ ", "xıiİ ", new string('b',4000), new string('b',6000), "çbc" }, values);
            Assert.Equal("nvarchar", columns[4].DataTypeName);
            Assert.Equal(4000, columns[2].ColumnSize);
            events.Add(JsonSerializer.Serialize(new { columns, values }));
            Assert.False(await reader.ReadAsync());
        }
        foreach (var (collation, count) in new[] {
            ("Latin1_General_100_CI_AS", 3),
            ("Latin1_General_100_CI_AS_SC", 2),
            ("Latin1_General_100_CI_AS_SC_UTF8", 2)
        })
        {
            await using var cmd = new SqlCommand($"""
                SELECT LEN(@s COLLATE {collation}),
                       LEN(CAST(@s AS NVARCHAR(MAX)) COLLATE {collation}),
                       CHARINDEX(N'x', @s COLLATE {collation}),
                       DATALENGTH(@s), DATALENGTH(CAST(@s AS NVARCHAR(MAX))),
                       DATALENGTH(CAST(0x002000 AS VARBINARY(MAX)))
                """, conn);
            cmd.Parameters.Add("@s", System.Data.SqlDbType.NVarChar, 16).Value = "😀x  ";
            await using var reader = await cmd.ExecuteReaderAsync();
            Assert.True(await reader.ReadAsync());
            int length = reader.GetInt32(0), position = reader.GetInt32(2);
            long wide = reader.GetInt64(1);
            int bytes = reader.GetInt32(3);
            long wideBytes = reader.GetInt64(4), binaryBytes = reader.GetInt64(5);
            Assert.Equal(10, bytes);
            Assert.Equal(10L, wideBytes);
            Assert.Equal(3L, binaryBytes);
            events.Add(JsonSerializer.Serialize(new { collation, length, position, wide, bytes, wideBytes, binaryBytes }));
            Assert.Equal(count, length);
            Assert.Equal(count, position);
            Assert.Equal((long)count, wide);
            Assert.False(await reader.ReadAsync());
        }
        foreach (var locale in new[] { "Turkish_CI_AS", "Turkish_CS_AS" })
        {
            await using var cmd = new SqlCommand($"""
                SELECT UPPER(v),LOWER(v),UPPER(LOWER(v)),LOWER(UPPER(v))
                FROM (SELECT @text COLLATE {locale} AS v) AS t
                """, conn);
            var parameter = cmd.Parameters.Add("@text", System.Data.SqlDbType.NVarChar, 16);
            foreach (var input in new string?[] { "IıİiŞ ", null })
            {
                parameter.Value = (object?)input ?? DBNull.Value;
                await using var reader = await cmd.ExecuteReaderAsync();
                Assert.True(await reader.ReadAsync());
                var values = new string?[4];
                for (int i = 0; i < values.Length; i++)
                    values[i] = reader.IsDBNull(i) ? null : reader.GetString(i);
                Assert.False(await reader.ReadAsync());
                events.Add(JsonSerializer.Serialize(new { locale, input, values }));
                Assert.Equal(input is null ? new string?[4] : new[] { "IIİİŞ ", "ııiiş ", "IIİİŞ ", "ııiiş " }, values);
            }
        }
        await Execute(conn, """
            CREATE TABLE TransformedKeys(id INT PRIMARY KEY, tr NVARCHAR(8) COLLATE Turkish_CI_AS,
                b NVARCHAR(8) COLLATE Latin1_General_BIN2);
            INSERT TransformedKeys VALUES (1,N'I',N'a'),(2,N'i',N'Z'),(3,N'ı',N'A');
            """);
        foreach (var template in new[] {
            "CAST(@ AS NVARCHAR(8))", "CONVERT(NVARCHAR(8),@)", "LEFT(@,1)",
            "SUBSTRING(@,1,1)", "RIGHT(@,1)", "LTRIM(RTRIM(@))", "REVERSE(@)"
        })
        {
            var key = template.Replace("@", "tr");
            var order = template.Replace("@", "b");
            foreach (var (sql, expected) in new[] {
                ($"SELECT id FROM TransformedKeys WHERE {key}=N'I' ORDER BY id", new[] { 1, 3 }),
                ($"SELECT MIN(id) FROM TransformedKeys GROUP BY {key} ORDER BY MIN(id)", new[] { 1, 2 }),
                ($"SELECT id FROM TransformedKeys ORDER BY {order}", new[] { 3, 2, 1 }),
                ($"SELECT TOP 1 id FROM TransformedKeys ORDER BY {order}", new[] { 3 })
            })
            {
                await using var cmd = new SqlCommand(sql, conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                var selected = new List<int>();
                while (await reader.ReadAsync()) selected.Add(reader.GetInt32(0));
                events.Add(JsonSerializer.Serialize(new { sql, selected }));
                Assert.Equal(expected, selected);
            }
        }
        await Execute(conn, "DROP TABLE TransformedKeys");
        await Execute(conn, """
            CREATE TABLE ConflictingKeys(id INT PRIMARY KEY, a NVARCHAR(8) COLLATE Turkish_CI_AS,
                b NVARCHAR(8) COLLATE Latin1_General_BIN2);
            INSERT ConflictingKeys VALUES (1,N'I',N'ı'),(2,N'A',N'A');
            """);
        foreach (var sql in new[] {
            "SELECT id FROM ConflictingKeys WHERE a=b",
            "SELECT id FROM ConflictingKeys WHERE a<>b",
            "SELECT id FROM ConflictingKeys WHERE a>b",
            "SELECT id FROM ConflictingKeys WHERE a LIKE b",
            "SELECT id FROM ConflictingKeys WHERE a IN (b)",
            "SELECT id FROM ConflictingKeys WHERE a BETWEEN b AND b",
            "UPDATE ConflictingKeys SET id=id+10 WHERE a=b",
            "DELETE FROM ConflictingKeys WHERE a=b"
        })
        {
            var error = await Assert.ThrowsAsync<SqlException>(() => Execute(conn,sql));
            Assert.Equal(468,error.Number);
            events.Add(JsonSerializer.Serialize(new { sql, error.Number, error.Class, error.State }));
        }
        await using var check = new SqlCommand(
            "SELECT id FROM ConflictingKeys WHERE a=b COLLATE Turkish_CI_AS ORDER BY id",conn);
        await using var survivors = await check.ExecuteReaderAsync();
        var ids = new List<int>();
        while (await survivors.ReadAsync()) ids.Add(survivors.GetInt32(0));
        Assert.Equal(new[] { 1,2 }, ids);
        events.Add(JsonSerializer.Serialize(new { survivors = ids }));
    }
}
