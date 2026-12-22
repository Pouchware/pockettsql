use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "a_cursor_follows_the_rows_of_its_table",
            setup: "CREATE TABLE CurRows (id INT PRIMARY KEY, v INT, s VARCHAR(5)); CREATE INDEX CurRowsV ON CurRows (v) INCLUDE (id); INSERT CurRows VALUES (1, 40, 'a'), (2, 30, 'b'), (3, 20, 'c'), (4, 10, 'd'); CREATE TABLE CurKeyless (id INT, v INT); INSERT CurKeyless VALUES (1, 1), (1, 1), (2, 2);",
            query: "BEGIN TRAN; DECLARE @i INT, @v INT, @log VARCHAR(200) = ''; DECLARE c CURSOR LOCAL  FOR SELECT id, v FROM CurRows; OPEN c; FETCH NEXT FROM c INTO @i, @v; WHILE @@FETCH_STATUS <> -1 BEGIN SET @log += CONCAT(@@FETCH_STATUS, ':', @i, ':', @v, ' '); IF @i = 1 BEGIN DELETE CurRows WHERE id = 3; UPDATE CurRows SET v = 31 WHERE id = 2; INSERT CurRows VALUES (9, 25, 'n'); END; FETCH NEXT FROM c INTO @i, @v; END; SELECT RTRIM(@log) AS l, @@CURSOR_ROWS AS n; ROLLBACK;",
            expected_rows: vec![
                vec!["0:1:40 0:2:31 0:4:10 0:9:25", "-1"],
            ],
        },
        Scenario {
            name: "a_keyset_cursor_marks_a_deleted_row",
            setup: "CREATE TABLE CurRows (id INT PRIMARY KEY, v INT, s VARCHAR(5)); CREATE INDEX CurRowsV ON CurRows (v) INCLUDE (id); INSERT CurRows VALUES (1, 40, 'a'), (2, 30, 'b'), (3, 20, 'c'), (4, 10, 'd'); CREATE TABLE CurKeyless (id INT, v INT); INSERT CurKeyless VALUES (1, 1), (1, 1), (2, 2);",
            query: "BEGIN TRAN; DECLARE @i INT, @v INT, @log VARCHAR(200) = ''; DECLARE c CURSOR LOCAL KEYSET FOR SELECT id, v FROM CurRows; OPEN c; FETCH NEXT FROM c INTO @i, @v; WHILE @@FETCH_STATUS <> -1 BEGIN SET @log += CONCAT(@@FETCH_STATUS, ':', @i, ':', @v, ' '); IF @i = 1 BEGIN DELETE CurRows WHERE id = 3; UPDATE CurRows SET v = 31 WHERE id = 2; INSERT CurRows VALUES (9, 25, 'n'); END; FETCH NEXT FROM c INTO @i, @v; END; SELECT RTRIM(@log) AS l, @@CURSOR_ROWS AS n; ROLLBACK;",
            expected_rows: vec![
                vec!["0:1:40 0:2:31 -2:0: 0:4:10", "4"],
            ],
        },
        Scenario {
            name: "a_static_cursor_keeps_its_rows",
            setup: "CREATE TABLE CurRows (id INT PRIMARY KEY, v INT, s VARCHAR(5)); CREATE INDEX CurRowsV ON CurRows (v) INCLUDE (id); INSERT CurRows VALUES (1, 40, 'a'), (2, 30, 'b'), (3, 20, 'c'), (4, 10, 'd'); CREATE TABLE CurKeyless (id INT, v INT); INSERT CurKeyless VALUES (1, 1), (1, 1), (2, 2);",
            query: "BEGIN TRAN; DECLARE @i INT, @v INT, @log VARCHAR(200) = ''; DECLARE c CURSOR LOCAL STATIC FOR SELECT id, v FROM CurRows ORDER BY id; OPEN c; FETCH NEXT FROM c INTO @i, @v; WHILE @@FETCH_STATUS <> -1 BEGIN SET @log += CONCAT(@@FETCH_STATUS, ':', @i, ':', @v, ' '); IF @i = 1 BEGIN DELETE CurRows WHERE id = 3; UPDATE CurRows SET v = 31 WHERE id = 2; INSERT CurRows VALUES (9, 25, 'n'); END; FETCH NEXT FROM c INTO @i, @v; END; SELECT RTRIM(@log) AS l, @@CURSOR_ROWS AS n; ROLLBACK;",
            expected_rows: vec![
                vec!["0:1:40 0:2:30 0:3:20 0:4:10", "4"],
            ],
        },
        Scenario {
            name: "a_cursor_follows_the_order_of_an_index",
            setup: "CREATE TABLE CurRows (id INT PRIMARY KEY, v INT, s VARCHAR(5)); CREATE INDEX CurRowsV ON CurRows (v) INCLUDE (id); INSERT CurRows VALUES (1, 40, 'a'), (2, 30, 'b'), (3, 20, 'c'), (4, 10, 'd'); CREATE TABLE CurKeyless (id INT, v INT); INSERT CurKeyless VALUES (1, 1), (1, 1), (2, 2);",
            query: "BEGIN TRAN; DECLARE @i INT, @v INT, @log VARCHAR(200) = ''; DECLARE c CURSOR LOCAL  FOR SELECT id, v FROM CurRows ORDER BY v; OPEN c; FETCH NEXT FROM c INTO @i, @v; WHILE @@FETCH_STATUS <> -1 BEGIN SET @log += CONCAT(@@FETCH_STATUS, ':', @i, ':', @v, ' '); IF @i = 4 AND @v = 10 UPDATE CurRows SET v = 35 WHERE id = 4; FETCH NEXT FROM c INTO @i, @v; END; SELECT RTRIM(@log) AS l, @@CURSOR_ROWS AS n; ROLLBACK;",
            expected_rows: vec![
                vec!["0:4:10 0:3:20 0:2:30 0:4:35 0:1:40", "-1"],
            ],
        },
        Scenario {
            name: "a_cursor_joins_the_present_rows",
            setup: "CREATE TABLE CurRows (id INT PRIMARY KEY, v INT, s VARCHAR(5)); CREATE INDEX CurRowsV ON CurRows (v) INCLUDE (id); INSERT CurRows VALUES (1, 40, 'a'), (2, 30, 'b'), (3, 20, 'c'), (4, 10, 'd'); CREATE TABLE CurKeyless (id INT, v INT); INSERT CurKeyless VALUES (1, 1), (1, 1), (2, 2);",
            query: "BEGIN TRAN; DECLARE @i INT, @v INT, @log VARCHAR(200) = ''; DECLARE c CURSOR LOCAL  FOR SELECT a.id, b.v FROM CurRows a JOIN CurRows b ON b.id = a.id ORDER BY a.id; OPEN c; FETCH NEXT FROM c INTO @i, @v; WHILE @@FETCH_STATUS <> -1 BEGIN SET @log += CONCAT(@@FETCH_STATUS, ':', @i, ':', @v, ' '); IF @i = 1 BEGIN DELETE CurRows WHERE id = 3; UPDATE CurRows SET v = 31 WHERE id = 2; INSERT CurRows VALUES (9, 25, 'n'); END; FETCH NEXT FROM c INTO @i, @v; END; SELECT RTRIM(@log) AS l, @@CURSOR_ROWS AS n; ROLLBACK;",
            expected_rows: vec![
                vec!["0:1:40 0:2:31 0:4:10 0:9:25", "-1"],
            ],
        },
        Scenario {
            name: "where_current_of_writes_the_row_of_the_cursor",
            setup: "CREATE TABLE CurRows (id INT PRIMARY KEY, v INT, s VARCHAR(5)); CREATE INDEX CurRowsV ON CurRows (v) INCLUDE (id); INSERT CurRows VALUES (1, 40, 'a'), (2, 30, 'b'), (3, 20, 'c'), (4, 10, 'd'); CREATE TABLE CurKeyless (id INT, v INT); INSERT CurKeyless VALUES (1, 1), (1, 1), (2, 2);",
            query: "BEGIN TRAN; DECLARE @i INT, @v INT, @log VARCHAR(200) = ''; DECLARE c CURSOR LOCAL  FOR SELECT id, v FROM CurRows FOR UPDATE OF v; OPEN c; FETCH NEXT FROM c INTO @i, @v; WHILE @@FETCH_STATUS <> -1 BEGIN SET @log += CONCAT(@@FETCH_STATUS, ':', @i, ':', @v, ' '); IF @i = 2 DELETE FROM CurRows WHERE CURRENT OF c; ELSE UPDATE r SET v = v + 1 FROM CurRows r WHERE CURRENT OF c; FETCH NEXT FROM c INTO @i, @v; END; SELECT RTRIM(@log) AS l, @@CURSOR_ROWS AS n; SELECT * FROM CurRows ORDER BY id; ROLLBACK; BEGIN TRAN; DEALLOCATE c; DECLARE c CURSOR LOCAL FOR SELECT id, v FROM CurKeyless; OPEN c; FETCH NEXT FROM c INTO @i, @v; UPDATE CurKeyless SET v = 5 WHERE CURRENT OF c; SELECT id, v FROM CurKeyless ORDER BY id, v; ROLLBACK;",
            expected_rows: vec![
                vec!["0:1:40 0:2:30 0:3:20 0:4:10", "-1"],
                vec!["1", "41", "a"],
                vec!["3", "21", "c"],
                vec!["4", "11", "d"],
                vec!["1", "1"],
                vec!["1", "5"],
                vec!["2", "2"],
            ],
        },
        Scenario {
            name: "text_sorts_like_the_language_of_its_collation",
            setup: "CREATE TABLE SortText (id INT PRIMARY KEY, a NVARCHAR(20) COLLATE Turkish_CI_AS, b VARCHAR(20), c NVARCHAR(20)); CREATE UNIQUE INDEX SortTextA ON SortText (a); CREATE INDEX SortTextB ON SortText (b); INSERT SortText VALUES (1, N'Çınar', 'Zebra', N'co-op'), (2, N'cam', 'élan', N'coop'), (3, N'Işık', 'eagle', N'Ørsted'), (4, N'İnci', 'EMU', N'æon'), (5, N'şeker', '-dash', N'zoo'), (6, N'Sema', '_under', N'é'), (7, N'öküz', '9lives', N'éb'), (8, N'oya', 'Ñandu', N'ea');",
            query: "SELECT id FROM SortText ORDER BY a; SELECT id FROM SortText ORDER BY b; SELECT id FROM SortText ORDER BY c;
                    SELECT id FROM SortText ORDER BY c COLLATE Latin1_General_CS_AS DESC; SELECT id FROM SortText ORDER BY a COLLATE Danish_Norwegian_CI_AS;
                    SELECT id FROM SortText WHERE a BETWEEN N'ç' AND N'i' ORDER BY id; SELECT id FROM SortText WHERE b > 'e' ORDER BY b;
                    SELECT id FROM SortText WHERE a LIKE N'[c-ı]%' ORDER BY id; SELECT id FROM SortText WHERE a IN (N'IŞIK', N'inci') ORDER BY id;
                    SELECT CONCAT(id, ':', ROW_NUMBER() OVER (ORDER BY c DESC)) AS r FROM SortText ORDER BY id;
                    SELECT IIF('é' < 'f', 1, 0) AS a, IIF('_' < '0', 1, 0) AS b, IIF('a' + CHAR(9) < 'a', 1, 0) AS c, IIF(N'straße' = N'STRASSE' COLLATE Latin1_General_CI_AS, 1, 0) AS d;",
            expected_rows: vec![
                vec!["2"],
                vec!["1"],
                vec!["3"],
                vec!["4"],
                vec!["8"],
                vec!["7"],
                vec!["6"],
                vec!["5"],
                vec!["5"],
                vec!["6"],
                vec!["7"],
                vec!["3"],
                vec!["2"],
                vec!["4"],
                vec!["8"],
                vec!["1"],
                vec!["4"],
                vec!["2"],
                vec!["1"],
                vec!["6"],
                vec!["8"],
                vec!["7"],
                vec!["3"],
                vec!["5"],
                vec!["5"],
                vec!["3"],
                vec!["7"],
                vec!["8"],
                vec!["6"],
                vec!["1"],
                vec!["2"],
                vec!["4"],
                vec!["2"],
                vec!["1"],
                vec!["4"],
                vec!["3"],
                vec!["8"],
                vec!["5"],
                vec!["6"],
                vec!["7"],
                vec!["1"],
                vec!["3"],
                vec!["3"],
                vec!["2"],
                vec!["4"],
                vec!["8"],
                vec!["1"],
                vec!["1"],
                vec!["2"],
                vec!["3"],
                vec!["3"],
                vec!["4"],
                vec!["1:6"],
                vec!["2:7"],
                vec!["3:2"],
                vec!["4:8"],
                vec!["5:1"],
                vec!["6:5"],
                vec!["7:3"],
                vec!["8:4"],
                vec!["1", "1", "1", "1"],
            ],
        },
        Scenario {
            name: "a_cursor_on_a_deleted_row_writes_nothing",
            setup: "CREATE TABLE CurErr (id INT PRIMARY KEY); INSERT CurErr VALUES (1);",
            query: "DECLARE @i INT; DECLARE c CURSOR LOCAL FOR SELECT id FROM CurErr; OPEN c; FETCH NEXT FROM c INTO @i; DELETE CurErr; BEGIN TRY UPDATE CurErr SET id = 1 WHERE CURRENT OF c; END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_SEVERITY() AS s, ERROR_STATE() AS st, ERROR_MESSAGE() AS m; END CATCH",
            expected_rows: vec![
                vec!["16947", "16", "1", "No rows were updated or deleted."],
            ],
        },
        Scenario {
            name: "rowguid_and_identity_pseudocolumns",
            setup: "CREATE TABLE Guids (id INT IDENTITY(5,1), g UNIQUEIDENTIFIER ROWGUIDCOL NOT NULL CONSTRAINT DF_Guids DEFAULT '00000000-0000-0000-0000-000000000007', v INT); INSERT Guids (v) VALUES (3), (4);",
            query: "SELECT $IDENTITY, $ROWGUID, v FROM Guids ORDER BY $IDENTITY; SELECT x.IDENTITYCOL, x.ROWGUIDCOL FROM Guids x WHERE x.$IDENTITY = 6; SELECT COUNT(*) AS c, $ROWGUID FROM Guids GROUP BY $ROWGUID; UPDATE Guids SET v += 1 OUTPUT inserted.$IDENTITY, deleted.$ROWGUID WHERE $IDENTITY = 5; SELECT name, is_rowguidcol FROM sys.columns WHERE object_id = OBJECT_ID('Guids') ORDER BY column_id; SELECT COLUMNPROPERTY(OBJECT_ID('Guids'), 'g', 'IsRowGuidCol') AS a, OBJECTPROPERTY(OBJECT_ID('Guids'), 'TableHasRowGuidCol') AS b; ALTER TABLE Guids ALTER COLUMN g DROP ROWGUIDCOL; SELECT OBJECTPROPERTY(OBJECT_ID('Guids'), 'TableHasRowGuidCol') AS b;",
            expected_rows: vec![
                vec!["5", "00000000-0000-0000-0000-000000000007", "3"],
                vec!["6", "00000000-0000-0000-0000-000000000007", "4"],
                vec!["6", "00000000-0000-0000-0000-000000000007"],
                vec!["2", "00000000-0000-0000-0000-000000000007"],
                vec!["5", "00000000-0000-0000-0000-000000000007"],
                vec!["id", "0"],
                vec!["g", "1"],
                vec!["v", "0"],
                vec!["1", "1"],
                vec!["0"],
            ],
        },
        Scenario {
            name: "sparse_columns_keep_their_property",
            setup: "CREATE TABLE SparseCols (id INT NOT NULL, a INT SPARSE NULL, b VARCHAR(9) SPARSE, c INT); ALTER TABLE SparseCols ALTER COLUMN c ADD SPARSE; ALTER TABLE SparseCols ALTER COLUMN a DROP SPARSE; INSERT SparseCols VALUES (1, NULL, 'x', 4);",
            query: "SELECT * FROM SparseCols; SELECT name, is_sparse FROM sys.columns WHERE object_id = OBJECT_ID('SparseCols') ORDER BY column_id;",
            expected_rows: vec![
                vec!["1", "NULL", "x", "4"],
                vec!["id", "0"],
                vec!["a", "0"],
                vec!["b", "1"],
                vec!["c", "1"],
            ],
        },
        Scenario {
            name: "checksums_have_the_values_of_the_server",
            setup: "",
            query: "SELECT CHECKSUM('abc') AS a, CHECKSUM('ABC ') AS b, BINARY_CHECKSUM('abc') AS c, CHECKSUM(1, 2) AS d, CHECKSUM(CAST(5000000000 AS BIGINT)) AS e, CHECKSUM(1, 'ab', CAST(NULL AS INT)) AS f, BINARY_CHECKSUM(N'Hello World') AS g; SELECT CHECKSUM(CHAR(223)) AS a, CHECKSUM(CHAR(233)) AS b, CHECKSUM(0x0102) AS c, CHECKSUM(CAST('01020304-0506-0708-090a-0b0c0d0e0f10' AS UNIQUEIDENTIFIER)) AS d, CHECKSUM(CAST(1.5 AS FLOAT), CAST(1.5 AS MONEY)) AS e; SELECT CHECKSUM(CAST('2024-01-02' AS DATE)) AS a, CHECKSUM(CAST('2024-01-02 03:04:05' AS DATETIME)) AS b, CHECKSUM(CAST('2024-01-02 03:04:05 +02:00' AS DATETIMEOFFSET)) AS c, CHECKSUM(CAST('03:04:05' AS TIME)) AS d; SELECT CHECKSUM(*) AS a, BINARY_CHECKSUM(*) AS b FROM (VALUES (1, 'a'), (2, 'b')) v(x, y);",
            expected_rows: vec![
                vec!["34400", "34400", "26435", "18", "705032705", "2147448847", "-1387148642"],
                vec!["7072", "914", "18", "-643974297", "-8373605"],
                vec!["45291", "3293111", "-204685213", "-1219149671"],
                vec!["158", "113"],
                vec!["175", "66"],
            ],
        },
        Scenario {
            name: "text_functions_do_not_keep_a_fixed_length",
            setup: "CREATE TABLE FixedText (a CHAR(5), b NCHAR(5)); INSERT FixedText VALUES ('ab', N'cd');",
            query: "SELECT RTRIM(a) AS a, LTRIM(b) AS b, UPPER(a) AS c, REVERSE(a) AS d, REVERSE(b) AS e, TRIM(b) AS f, COALESCE(b, 'q') AS g INTO LooseText FROM FixedText;
                    SELECT DATALENGTH(a) AS a, DATALENGTH(b) AS b, DATALENGTH(c) AS c, DATALENGTH(d) AS d, DATALENGTH(e) AS e, DATALENGTH(f) AS f, DATALENGTH(g) AS g FROM LooseText;
                    SELECT name, TYPE_NAME(system_type_id) AS t, max_length FROM sys.columns WHERE object_id = OBJECT_ID('LooseText') ORDER BY column_id;
                    SELECT DATALENGTH(q) AS n FROM (SELECT CAST('a' AS CHAR(3)) AS q UNION ALL SELECT CAST('b' AS CHAR(6))) x;
                    SELECT REVERSE('abc') AS a, REVERSE(123) AS b;",
            expected_rows: vec![
                vec!["2", "10", "5", "5", "10", "4", "10"],
                vec!["a", "varchar", "5"],
                vec!["b", "nvarchar", "10"],
                vec!["c", "varchar", "5"],
                vec!["d", "varchar", "5"],
                vec!["e", "nvarchar", "10"],
                vec!["f", "nvarchar", "10"],
                vec!["g", "nvarchar", "10"],
                vec!["6"],
                vec!["6"],
                vec!["cba", "321"],
            ],
        },
        Scenario {
            name: "a_row_gets_one_value_from_a_sequence",
            setup: "CREATE SEQUENCE SeqRow START WITH 1; CREATE TABLE SeqRows (id INT, a INT, b INT DEFAULT (NEXT VALUE FOR SeqRow), c INT DEFAULT (NEXT VALUE FOR SeqRow)); CREATE TABLE SeqSrc (id INT); INSERT SeqSrc VALUES (1), (2), (3);",
            query: "SELECT NEXT VALUE FOR SeqRow AS a, NEXT VALUE FOR dbo.SeqRow AS b;
                    SELECT id, NEXT VALUE FOR SeqRow AS a, NEXT VALUE FOR SeqRow + 100 AS b FROM SeqSrc;
                    SELECT id, NEXT VALUE FOR SeqRow OVER (ORDER BY id DESC) AS a, NEXT VALUE FOR SeqRow OVER (ORDER BY id DESC) AS b FROM SeqSrc ORDER BY id;
                    INSERT SeqRows (id) VALUES (1); INSERT SeqRows (id) VALUES (2), (3); INSERT SeqRows (id, a) VALUES (4, NEXT VALUE FOR SeqRow);
                    INSERT SeqRows (id, a, b, c) VALUES (5, NEXT VALUE FOR SeqRow, 0, 0), (6, NEXT VALUE FOR SeqRow, 0, 0);
                    INSERT SeqRows (id) SELECT id + 6 FROM SeqSrc; UPDATE SeqRows SET b = NEXT VALUE FOR SeqRow, c = NEXT VALUE FOR SeqRow WHERE id = 1;
                    SELECT id, a, b, c FROM SeqRows ORDER BY id;
                    MERGE SeqRows AS t USING SeqSrc AS s ON t.id = s.id + 50 WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id + 50);
                    SELECT COUNT(DISTINCT b) AS d, SUM(c - b) AS e FROM SeqRows WHERE id > 50;",
            expected_rows: vec![
                vec!["1", "1"],
                vec!["1", "2", "102"],
                vec!["2", "3", "103"],
                vec!["3", "4", "104"],
                vec!["1", "7", "7"],
                vec!["2", "6", "6"],
                vec!["3", "5", "5"],
                vec!["1", "NULL", "17", "17"],
                vec!["2", "NULL", "9", "9"],
                vec!["3", "NULL", "10", "10"],
                vec!["4", "11", "11", "11"],
                vec!["5", "12", "0", "0"],
                vec!["6", "13", "0", "0"],
                vec!["7", "NULL", "14", "14"],
                vec!["8", "NULL", "15", "15"],
                vec!["9", "NULL", "16", "16"],
                vec!["3", "0"],
            ],
        },
        Scenario {
            name: "a_sequence_keeps_its_type_and_counter",
            setup: "CREATE SEQUENCE SeqStep START WITH 5 INCREMENT BY 5; CREATE SEQUENCE SeqTiny AS TINYINT; CREATE SEQUENCE SeqDown AS INT INCREMENT BY -1; CREATE SEQUENCE SeqEnd AS INT START WITH 1 MINVALUE 1 MAXVALUE 2 CACHE 2; CREATE SEQUENCE SeqDec AS DECIMAL(10, 0) START WITH 7;",
            query: "SELECT NEXT VALUE FOR SeqStep AS a, NEXT VALUE FOR SeqTiny AS b, NEXT VALUE FOR SeqDown AS c, NEXT VALUE FOR SeqDec AS d;
                    SELECT NEXT VALUE FOR SeqStep AS a; SELECT CAST(current_value AS INT) AS c, CAST(last_used_value AS INT) AS l, CAST(start_value AS INT) AS s FROM sys.sequences WHERE name = 'SeqStep';
                    ALTER SEQUENCE SeqStep INCREMENT BY 2; SELECT NEXT VALUE FOR SeqStep AS a; ALTER SEQUENCE SeqStep RESTART; SELECT NEXT VALUE FOR SeqStep AS a;
                    BEGIN TRAN; ALTER SEQUENCE SeqStep RESTART WITH 900; ROLLBACK; SELECT NEXT VALUE FOR SeqStep AS a;
                    SELECT NEXT VALUE FOR SeqEnd AS a; SELECT NEXT VALUE FOR SeqEnd AS a;
                    BEGIN TRY SELECT NEXT VALUE FOR SeqEnd AS a END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_MESSAGE() AS m END CATCH;
                    SELECT name, TYPE_NAME(system_type_id) AS t, precision, is_exhausted, is_cached, cache_size FROM sys.sequences WHERE name LIKE 'Seq%' AND name <> 'SeqRow' ORDER BY name;
                    BEGIN TRY EXEC('SELECT DISTINCT NEXT VALUE FOR SeqStep') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n END CATCH;
                    BEGIN TRY EXEC('SELECT 1 WHERE NEXT VALUE FOR SeqStep > 0') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n END CATCH;
                    BEGIN TRY EXEC('SELECT NEXT VALUE FOR SeqStep FROM sys.objects ORDER BY name') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n END CATCH;",
            expected_rows: vec![
                vec!["5", "0", "2147483647", "7"],
                vec!["10"],
                vec!["10", "10", "5"],
                vec!["12"],
                vec!["5"],
                vec!["7"],
                vec!["1"],
                vec!["2"],
                vec!["11728", "The sequence object 'SeqEnd' has reached its minimum or maximum value. Restart the sequence object to allow new values to be generated."],
                vec!["SeqDec", "decimal", "10", "0", "1", "NULL"],
                vec!["SeqDown", "int", "10", "0", "1", "NULL"],
                vec!["SeqEnd", "int", "10", "1", "1", "2"],
                vec!["SeqStep", "bigint", "19", "0", "1", "NULL"],
                vec!["SeqTiny", "tinyint", "3", "0", "1", "NULL"],
                vec!["11721"],
                vec!["11720"],
                vec!["11723"],
            ],
        },
        Scenario {
            name: "a_failed_insert_uses_its_identity_values",
            setup: "CREATE TABLE FailId (id INT IDENTITY PRIMARY KEY, a INT NOT NULL, b INT CHECK (b > 0), c INT UNIQUE, d VARCHAR(2)); CREATE TABLE FailPlain (id INT IDENTITY(100, -10), a INT NOT NULL);",
            query: "INSERT FailId (a, c) VALUES (1, 1);
                    BEGIN TRY INSERT FailId (a) VALUES (NULL) END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, IDENT_CURRENT('FailId') AS i END CATCH;
                    BEGIN TRY INSERT FailId (a, b) VALUES (1, 0) END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, IDENT_CURRENT('FailId') AS i END CATCH;
                    BEGIN TRY INSERT FailId (a, d) VALUES (1, 'abc') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, IDENT_CURRENT('FailId') AS i END CATCH;
                    BEGIN TRY INSERT FailId (a, c) VALUES (1, 1) END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, IDENT_CURRENT('FailId') AS i END CATCH;
                    BEGIN TRY INSERT FailId (a, c) VALUES (1, 5), (NULL, 6), (1, 7) END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, IDENT_CURRENT('FailId') AS i END CATCH;
                    BEGIN TRY EXEC sp_executesql N'INSERT INTO FailId (a) VALUES (@a)', N'@a INT', NULL END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, IDENT_CURRENT('FailId') AS i END CATCH;
                    INSERT FailId (a, c) VALUES (2, 8); SELECT id, a FROM FailId ORDER BY id;
                    BEGIN TRY INSERT FailPlain VALUES (NULL) END TRY BEGIN CATCH END CATCH; INSERT FailPlain VALUES (1); SELECT id FROM FailPlain;
                    CREATE TABLE #f (id INT IDENTITY, a INT NOT NULL); BEGIN TRY INSERT #f VALUES (NULL) END TRY BEGIN CATCH END CATCH; INSERT #f VALUES (1); SELECT id FROM #f;",
            expected_rows: vec![
                vec!["515", "2"],
                vec!["547", "3"],
                vec!["2628", "4"],
                vec!["2627", "5"],
                vec!["515", "7"],
                vec!["515", "8"],
                vec!["1", "1"],
                vec!["9", "2"],
                vec!["90"],
                vec!["2"],
            ],
        },
        Scenario {
            name: "cte_chained_with_column_aliases",
            setup: "",
            query: "WITH a(x) AS (SELECT 10 UNION ALL SELECT 20), b(x, y) AS (SELECT x, x * 2 FROM a) SELECT x, y FROM b ORDER BY x;",
            expected_rows: vec![vec!["10", "20"], vec!["20", "40"]],
        },
        Scenario {
            name: "cte_recursive_maxrecursion",
            setup: "",
            query: "WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT n FROM r ORDER BY n OPTION (MAXRECURSION 10); BEGIN TRY WITH inf AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM inf) SELECT COUNT(*) FROM inf OPTION (MAXRECURSION 5); END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS Err; END CATCH;",
            expected_rows: vec![
                vec!["1"],
                vec!["2"],
                vec!["3"],
                vec!["4"],
                vec!["5"],
                vec!["530"],
            ],
        },
        Scenario {
            name: "cte_recursion_stops_after_100_steps",
            setup: "CREATE TABLE RcT (n INT); EXEC ('CREATE VIEW RcV AS WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 150) SELECT n FROM r');",
            query: "WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 101) SELECT COUNT(*) FROM r;
                    BEGIN TRY WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 102) INSERT RcT SELECT n FROM r; END TRY BEGIN CATCH SELECT CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY INSERT RcT SELECT n FROM RcV; END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    SELECT COUNT(*) FROM RcT; SELECT COUNT(*) FROM RcV OPTION (MAXRECURSION 149);
                    WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 300) INSERT RcT SELECT n FROM r OPTION (MAXRECURSION 0);
                    WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 200) DELETE t FROM RcT t JOIN r ON r.n = t.n OPTION (MAXRECURSION 200);
                    SELECT COUNT(*) FROM RcT;",
            expected_rows: vec![
                vec!["101"],
                vec!["530 1 The statement terminated. The maximum recursion 100 has been exhausted before statement completion."],
                vec!["530"],
                vec!["0"],
                vec!["150"],
                vec!["100"],
            ],
        },
        Scenario {
            name: "cte_with_two_recursive_members",
            setup: "",
            query: "WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3 UNION ALL SELECT x.n + 10 FROM r AS x WHERE x.n < 3) SELECT n FROM r ORDER BY n;
                    BEGIN TRY EXEC ('WITH r AS (SELECT 1 AS n UNION SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('WITH r AS (SELECT 1 AS n UNION ALL SELECT a.n + 1 FROM r a JOIN r b ON a.n = b.n) SELECT n FROM r') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3 UNION ALL SELECT 5) SELECT n FROM r') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;",
            expected_rows: vec![vec!["1"], vec!["2"], vec!["3"], vec!["11"], vec!["12"], vec!["252"], vec!["253"], vec!["247"]],
        },
        Scenario {
            name: "write_clause_changes_a_part_of_a_value",
            setup: "CREATE TABLE WrT (id INT, a VARCHAR(MAX), b VARBINARY(MAX)); INSERT WrT VALUES (1, 'hello world', 0x0102030405), (2, NULL, NULL);",
            query: "UPDATE WrT SET a.WRITE('XX', 0, 2), b.WRITE(0xFFFF, 1, 1) WHERE id = 1; SELECT a, CONVERT(VARCHAR(20), b, 2) FROM WrT WHERE id = 1;
                    UPDATE WrT SET a.WRITE('!', 11, 0), b.WRITE(0xEE, NULL, 0) WHERE id = 1; SELECT a, CONVERT(VARCHAR(20), b, 2) FROM WrT WHERE id = 1;
                    UPDATE WrT SET a.WRITE('zz', 3, NULL), b.WRITE(NULL, 1, 7) WHERE id = 1; SELECT a, CONVERT(VARCHAR(20), b, 2) FROM WrT WHERE id = 1;
                    BEGIN TRY UPDATE WrT SET a.WRITE('q', 50, 0) WHERE id = 1 END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY UPDATE WrT SET a.WRITE('q', 0, -1) WHERE id = 1 END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY UPDATE WrT SET a.WRITE('q', 0, 0) WHERE id = 2 END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;",
            expected_rows: vec![
                vec!["XXllo world", "01FFFF030405"],
                vec!["XXllo world!", "01FFFF030405EE"],
                vec!["XXlzz", "01"],
                vec!["582", "Offset is greater than the length of the column to be updated in write."],
                vec!["583", "Negative offset or length in write."],
                vec!["5302", "Mutator 'write()' on 'a' cannot be called on a null value."],
            ],
        },
        Scenario {
            name: "identity_after_a_trigger_without_an_identity",
            setup: "CREATE TABLE ItA (id INT IDENTITY(10, 5), q INT); CREATE TABLE ItLog (a INT);
                    EXEC('CREATE TRIGGER ItTr ON ItA AFTER INSERT AS BEGIN SET NOCOUNT ON; INSERT ItLog SELECT q FROM inserted END');",
            query: "INSERT ItA VALUES (1); SELECT @@IDENTITY, SCOPE_IDENTITY();
                    INSERT ItLog VALUES (2); SELECT @@IDENTITY, SCOPE_IDENTITY();
                    INSERT ItA VALUES (3); MERGE ItLog t USING (SELECT 9 AS a) s ON t.a = s.a WHEN NOT MATCHED THEN INSERT VALUES (a); SELECT @@IDENTITY, SCOPE_IDENTITY();",
            expected_rows: vec![vec!["10", "10"], vec!["NULL", "NULL"], vec!["NULL", "NULL"]],
        },
        Scenario {
            name: "exec_with_default_arguments",
            setup: "EXEC('CREATE PROCEDURE ExD @a INT = 1, @b VARCHAR(10) = ''dd'', @o INT = 7 OUTPUT AS BEGIN SELECT @a, @b, @o; SET @o = 9 END');",
            query: "EXEC ExD DEFAULT, DEFAULT, DEFAULT; EXEC ExD 5, DEFAULT; EXEC ExD @b = DEFAULT, @a = 3;
                    DECLARE @o INT = 3; EXEC ExD DEFAULT, 'q', @o OUTPUT; SELECT @o;",
            expected_rows: vec![vec!["1", "dd", "7"], vec!["5", "dd", "7"], vec!["3", "dd", "7"], vec!["1", "q", "3"], vec!["9"]],
        },
        Scenario {
            name: "messages_follow_printf",
            setup: "",
            query: "BEGIN TRY RAISERROR('[%5d][%-5d][%05d][%x][%#X][%.2s][%-6s][%*d][%s]', 16, 3, 42, 42, 42, 255, 255, 'abc', 'ab', 4, 7) END TRY BEGIN CATCH SELECT ERROR_MESSAGE(), ERROR_STATE() END CATCH;
                    BEGIN TRY RAISERROR('%d', 16, 1, 'abc') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY() END CATCH;
                    BEGIN TRY RAISERROR('100%', 16, 1) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY THROW 50001, '5%% of 100%', 1 END TRY BEGIN CATCH SELECT ERROR_NUMBER(), LEN(ERROR_MESSAGE()) END CATCH;
                    SELECT FORMATMESSAGE('%03d|%s|%d', 7, 'x', NULL), LEN(FORMATMESSAGE('%s', REPLICATE('x', 3000)));",
            expected_rows: vec![
                vec!["[   42][42   ][00042][ff][0XFF][ab][ab    ][   7][(null)]", "3"],
                vec!["2786", "16"],
                vec!["2787", "Invalid format specification: '%'."],
                vec!["50001", "0"],
                vec!["007|x|(null)", "2047"],
            ],
        },
        Scenario {
            name: "constraint_errors_of_a_table_with_a_trigger",
            setup: "CREATE TABLE TrO (id INT PRIMARY KEY); CREATE TABLE TrK (id INT PRIMARY KEY, c VARCHAR(9) CONSTRAINT TrKu UNIQUE, o INT NULL CONSTRAINT TrKo REFERENCES TrO(id), p INT NULL CONSTRAINT TrKp REFERENCES TrK(id));
                    INSERT TrO VALUES (1); INSERT TrK VALUES (1, 'a', 1, 1); EXEC('CREATE TRIGGER TrKt ON TrK AFTER INSERT, UPDATE, DELETE AS SET NOCOUNT ON');",
            query: "BEGIN TRY INSERT TrK VALUES (2, 'A', 1, 1) END TRY BEGIN CATCH SELECT ERROR_MESSAGE() END CATCH;
                    BEGIN TRY INSERT TrK VALUES (2, 'b', 1, 99) END TRY BEGIN CATCH SELECT LEFT(ERROR_MESSAGE(), 91) END CATCH;
                    INSERT TrK VALUES (2, 'b', 1, 1);
                    BEGIN TRY DELETE TrK WHERE id = 1 END TRY BEGIN CATCH SELECT LEFT(ERROR_MESSAGE(), 89) END CATCH;",
            expected_rows: vec![
                vec!["Violation of UNIQUE KEY constraint 'TrKu'. Cannot insert duplicate key in object 'dbo.TrK'. The duplicate key value is (A)."],
                vec!["The INSERT statement conflicted with the FOREIGN KEY SAME TABLE constraint \"TrKp\". The conf"],
                vec!["The DELETE statement conflicted with the SAME TABLE REFERENCE constraint \"TrKp\". The conf"],
            ],
        },
        Scenario {
            name: "computed_text_compares_by_its_collation",
            setup: "CREATE TABLE CtT (id INT, v VARCHAR(9), b VARCHAR(9) COLLATE Latin1_General_BIN2); INSERT CtT VALUES (1, 'beta', 'beta'), (2, 'Alfa', 'Alfa'), (3, '_x', '_x'), (4, 'BETA', 'BETA');",
            query: "SELECT v FROM (VALUES ('b'), ('A'), ('_')) t(v) ORDER BY v; SELECT COUNT(DISTINCT v) FROM (VALUES ('b'), ('B'), ('_')) t(v);
                    SELECT COUNT(*) FROM (SELECT DISTINCT value FROM STRING_SPLIT('b,B,_', ',')) t;
                    SELECT COUNT(DISTINCT v + 'x'), COUNT(DISTINCT ISNULL(v, '')), COUNT(DISTINCT b + 'x') FROM CtT;
                    SELECT COUNT(*) FROM (SELECT DISTINCT CONCAT(v, 'x') x FROM CtT) t; SELECT COUNT(*) FROM (SELECT v + 'x' x FROM CtT GROUP BY v + 'x') t;
                    SELECT id FROM CtT ORDER BY b + '', id;
                    SELECT COUNT(*) FROM OPENJSON('{\"a\":1,\"A\":2}') WHERE [key] = 'a';",
            expected_rows: vec![
                vec!["_"], vec!["A"], vec!["b"], vec!["2"], vec!["2"], vec!["3", "3", "4"], vec!["3"], vec!["3"],
                vec!["2"], vec!["4"], vec!["3"], vec!["1"], vec!["1"],
            ],
        },
        Scenario {
            name: "stored_dates_do_not_depend_on_dateformat",
            setup: "CREATE TABLE SdT (d DATETIME, e DATE, x DATETIME2 NULL, m AS MONTH(d)); INSERT SdT (d, e) VALUES ('20240801', '20240801');",
            query: "SET DATEFORMAT dmy; SELECT MONTH(d), m, DATENAME(MONTH, d), DATEDIFF(DAY, '20240101', d), CONVERT(CHAR(8), DATEADD(DAY, 1, d), 112), CONVERT(CHAR(8), CAST(d AS DATE), 112) FROM SdT;
                    UPDATE SdT SET x = d; SELECT CONVERT(CHAR(8), x, 112) FROM SdT;
                    DECLARE @d DATETIME = '20240801'; SELECT MONTH(@d), DATEPART(DAY, @d);
                    SELECT CONVERT(CHAR(8), CAST('03/04/2024' AS DATETIME), 112), MONTH('03/04/2024'), CONVERT(CHAR(8), IIF(1 = 0, @d, '03/04/2024'), 112), CONVERT(CHAR(8), TRY_CAST('12/13/2024' AS DATETIME), 112);",
            expected_rows: vec![
                vec!["8", "8", "August", "213", "20240802", "20240801"], vec!["20240801"], vec!["8", "1"], vec!["20240403", "4", "20240403", "NULL"],
            ],
        },
        Scenario {
            name: "week_numbers_follow_datefirst",
            setup: "",
            query: "SET DATEFIRST 1; SELECT DATEPART(WEEK, '20240204'), DATEPART(WEEK, '20240205'), DATENAME(WEEK, '20230102'); SET DATEFIRST 3; SELECT DATEPART(WEEK, '20240207'), DATEPART(WEEK, '20230103'); SET DATEFIRST 7; SELECT DATEPART(WEEK, '20240204');",
            expected_rows: vec![vec!["5", "6", "2"], vec!["7", "1"], vec!["6"]],
        },
        Scenario {
            name: "language_names_months_and_days",
            setup: "",
            query: "SET LANGUAGE Turkish; SELECT DATENAME(MONTH, '20240801'), DATENAME(WEEKDAY, '20240801'), CONVERT(NVARCHAR(30), CAST('20240801' AS DATETIME), 106), CONVERT(VARCHAR(30), CAST('20240801' AS DATETIME), 106), CONVERT(CHAR(8), CAST(N'5 Ocak 2024' AS DATE), 112), CONVERT(CHAR(8), TRY_CAST('5 Feb 2024' AS DATE), 112), @@LANGID;
                    SET LANGUAGE German; SELECT DATENAME(MONTH, '20240301'), CONVERT(CHAR(8), CAST('5 Dez 2024' AS DATE), 112); SET LANGUAGE us_english; SELECT DATENAME(MONTH, '20240301');",
            expected_rows: vec![
                vec!["Ağustos", "Perşembe", "01 Ağu 2024", "01 Agu 2024", "20240105", "NULL", "22"], vec!["März", "20241205"], vec!["March"],
            ],
        },
        Scenario {
            name: "one_letter_changes_case_to_one_letter",
            setup: "",
            query: "SELECT UNICODE(LOWER(N'İ')), LEN(LOWER(N'İ')), UPPER(N'ß'), UNICODE(LOWER(N'ẞ')), UPPER(N'ÿ'), UNICODE(UPPER(N'µ')), UNICODE(UPPER(N'ﬁ')), UNICODE(LOWER(N'Ș')), UNICODE(LOWER(N'Ș' COLLATE Latin1_General_100_CI_AS));",
            expected_rows: vec![vec!["105", "1", "ß", "7838", "Ÿ", "181", "64257", "536", "537"]],
        },
        Scenario {
            name: "merge_clauses_see_only_their_rows",
            setup: "CREATE TABLE McT (id INT PRIMARY KEY, v INT, w INT DEFAULT 3); CREATE TABLE McS (id INT, v INT); INSERT McT (id, v) VALUES (1, 1), (8, 8), (9, 9); INSERT McS VALUES (1, 5), (2, 6), (3, 0)",
            query: "MERGE McT t USING McS s ON t.id = s.id
                    WHEN MATCHED AND s.v > 1 THEN UPDATE SET v = s.v, w = DEFAULT
                    WHEN NOT MATCHED AND v > 0 THEN INSERT (id, v) VALUES (id + 10, v)
                    WHEN NOT MATCHED BY SOURCE AND v = 9 THEN UPDATE SET v = v + 1
                    WHEN NOT MATCHED BY SOURCE AND id = 8 THEN DELETE;
                    SELECT id, v, w FROM McT ORDER BY id;",
            expected_rows: vec![vec!["1", "5", "3"], vec!["9", "10", "3"], vec!["12", "6", "3"]],
        },
        Scenario {
            name: "translate_follows_the_collation",
            setup: "",
            query: "SELECT TRANSLATE('Alpha', 'abc', 'xyz'), TRANSLATE('Alpha', 'aA', '12'), TRANSLATE('ABC' COLLATE Latin1_General_CS_AS, 'abc', 'xyz'), TRANSLATE('[a]', '[]', '()');
                    BEGIN TRY SELECT TRANSLATE('ABC', 'ab', 'xyz') END TRY BEGIN CATCH SELECT CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE()) END CATCH;",
            expected_rows: vec![vec!["xlphx", "1lph1", "ABC", "(a)"], vec!["9828 1"]],
        },
        Scenario {
            name: "integer_literal_beside_a_decimal_counts_its_digits",
            setup: "CREATE TABLE LdT (d DECIMAL(10, 3) NOT NULL, i INT NOT NULL); INSERT LdT VALUES (1.5, 4);",
            query: "SELECT COALESCE(d, 0) AS a, IIF(i = 4, d, 100) AS b, CASE i WHEN 4 THEN d ELSE -1 END AS c, COALESCE(d, i) AS e, GREATEST(d, 12345678) AS f, IIF(i = 4, CAST(d AS MONEY), 0) AS g INTO LdU FROM LdT;
                    SELECT name, TYPE_NAME(system_type_id), precision, scale FROM sys.columns WHERE object_id = OBJECT_ID('LdU') ORDER BY column_id;",
            expected_rows: vec![
                vec!["a", "decimal", "10", "3"],
                vec!["b", "decimal", "10", "3"],
                vec!["c", "decimal", "10", "3"],
                vec!["e", "decimal", "13", "3"],
                vec!["f", "decimal", "11", "3"],
                vec!["g", "money", "19", "4"],
            ],
        },
        Scenario {
            name: "isnumeric_takes_the_parts_of_a_number",
            setup: "",
            query: "SELECT v, ISNUMERIC(v) FROM (VALUES (1, '1e5'), (2, '1d2'), (3, '-'), (4, '.'), (5, '$1,234.5'), (6, '1,2,3'), (7, '- 5'), (8, '1e'), (9, '--1'), (10, '$1e5'), (11, '1$'), (12, '0x1'), (13, ''), (14, '1e400'), (15, '$99999999999999999')) AS t(i, v) ORDER BY i;",
            expected_rows: vec![
                vec!["1e5", "1"], vec!["1d2", "1"], vec!["-", "1"], vec![".", "1"], vec!["$1,234.5", "1"], vec!["1,2,3", "1"], vec!["- 5", "1"],
                vec!["1e", "0"], vec!["--1", "0"], vec!["$1e5", "0"], vec!["1$", "0"], vec!["0x1", "0"], vec!["", "0"], vec!["1e400", "0"],
                vec!["$99999999999999999", "0"],
            ],
        },
        Scenario {
            name: "dml_update_from_join_and_delete_from_join",
            setup: "CREATE TABLE Inv (Id INT PRIMARY KEY, Qty INT); CREATE TABLE Adj (Id INT PRIMARY KEY, Delta INT, RemoveFlag BIT); INSERT INTO Inv VALUES (1, 10), (2, 20), (3, 30); INSERT INTO Adj VALUES (1, 5, 0), (2, 0, 1);",
            query: "UPDATE i SET i.Qty = i.Qty + a.Delta FROM Inv i JOIN Adj a ON i.Id = a.Id WHERE a.RemoveFlag = 0; DELETE i FROM Inv i JOIN Adj a ON i.Id = a.Id WHERE a.RemoveFlag = 1; SELECT Id, Qty FROM Inv ORDER BY Id;",
            expected_rows: vec![vec!["1", "15"], vec!["3", "30"]],
        },
        Scenario {
            name: "dml_insert_select_and_select_into_temp",
            setup: "CREATE TABLE SrcT (Id INT, Name NVARCHAR(10)); CREATE TABLE DstT (Id INT, Name NVARCHAR(10)); INSERT INTO SrcT VALUES (1, N'A'), (2, N'B');",
            query: "INSERT INTO DstT (Id, Name) SELECT Id, Name FROM SrcT WHERE Id > 1; SELECT Id, Name INTO #TmpS FROM SrcT; SELECT Id, Name FROM DstT; SELECT COUNT(*) FROM #TmpS;",
            expected_rows: vec![vec!["2", "B"], vec!["2"]],
        },
        Scenario {
            name: "dml_insert_exec_proc",
            setup: "CREATE PROCEDURE dbo.GetSeqRows @MinV INT AS BEGIN SELECT @MinV AS V UNION ALL SELECT @MinV + 10; END;",
            query: "CREATE TABLE #Dest (V INT); INSERT INTO #Dest EXEC dbo.GetSeqRows @MinV = 5; SELECT V FROM #Dest ORDER BY V;",
            expected_rows: vec![vec!["5"], vec!["15"]],
        },
        Scenario {
            name: "dml_output_inserted_deleted_into",
            setup: "CREATE TABLE ItemsO (Id INT PRIMARY KEY, V INT); INSERT INTO ItemsO VALUES (1, 10);",
            query: "DECLARE @Log TABLE (OldV INT, NewV INT); INSERT INTO ItemsO (Id, V) OUTPUT INSERTED.Id, INSERTED.V VALUES (2, 20); UPDATE ItemsO SET V = V + 5 OUTPUT DELETED.V, INSERTED.V INTO @Log WHERE Id = 1; SELECT OldV, NewV FROM @Log;",
            expected_rows: vec![vec!["2", "20"], vec!["10", "15"]],
        },
        Scenario {
            name: "dml_merge_extra_and_predicates",
            setup: "CREATE TABLE MT (Id INT PRIMARY KEY, V INT); INSERT INTO MT VALUES (1, 10), (2, 20);",
            query: "MERGE INTO MT AS t USING (VALUES (1, 0), (2, 99), (3, -1), (4, 40)) AS s(Id, V) ON t.Id = s.Id WHEN MATCHED AND s.V = 0 THEN DELETE WHEN MATCHED THEN UPDATE SET t.V = s.V WHEN NOT MATCHED AND s.V > 0 THEN INSERT (Id, V) VALUES (s.Id, s.V); SELECT Id, V FROM MT ORDER BY Id;",
            expected_rows: vec![vec!["2", "99"], vec!["4", "40"]],
        },
        Scenario {
            name: "joined_updates_keep_the_join_rules",
            setup: "CREATE TABLE JoinT (id INT PRIMARY KEY, a INT, b VARCHAR(9)); INSERT JoinT VALUES (1, 1, 'x'), (2, 2, 'y'), (3, 3, 'z');
                    CREATE TABLE JoinS (id INT, c INT, k INT); INSERT JoinS VALUES (1, 10, 1), (2, 20, 1), (2, 21, 2), (9, 90, 9);",
            query: "UPDATE t SET b = ISNULL(CAST(s.c AS VARCHAR(9)), 'none') FROM JoinT t LEFT JOIN JoinS s ON s.id = t.id AND s.k = 1; SELECT @@ROWCOUNT; SELECT * FROM JoinT ORDER BY id;
                    UPDATE t SET a = -1 FROM JoinT t LEFT JOIN JoinS s ON s.id = t.id WHERE s.id IS NULL; SELECT @@ROWCOUNT; SELECT * FROM JoinT ORDER BY id;
                    UPDATE t SET a = t.a + 1 FROM JoinS s RIGHT JOIN JoinT t ON s.id = t.id AND s.k = 1; SELECT @@ROWCOUNT;
                    UPDATE t SET a = 5 FROM JoinT t FULL JOIN JoinS s ON s.id = t.id AND s.k = 1; SELECT @@ROWCOUNT;
                    UPDATE t SET a = 100 + ISNULL(k.c, 0) FROM JoinT t OUTER APPLY (SELECT TOP (1) c FROM JoinS s WHERE s.id = t.id ORDER BY s.c DESC) k; SELECT * FROM JoinT ORDER BY id;
                    UPDATE t SET a = 200 + k.c FROM JoinT t CROSS APPLY (SELECT TOP (1) c FROM JoinS s WHERE s.id = t.id ORDER BY s.c DESC) k; SELECT * FROM JoinT ORDER BY id;
                    UPDATE d SET a = n * 10 FROM (SELECT id, a, ROW_NUMBER() OVER (ORDER BY id DESC) n FROM JoinT) d; SELECT * FROM JoinT ORDER BY id;
                    DELETE d FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY id DESC) n FROM JoinT) d WHERE n = 1; SELECT id FROM JoinT ORDER BY id;
                    BEGIN TRY EXEC ('UPDATE JoinT SET a = 8 FROM JoinT x JOIN JoinT y ON y.id = x.id') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;",
            expected_rows: vec![
                vec!["3"],
                vec!["1", "1", "10"],
                vec!["2", "2", "20"],
                vec!["3", "3", "none"],
                vec!["1"],
                vec!["1", "1", "10"],
                vec!["2", "2", "20"],
                vec!["3", "-1", "none"],
                vec!["3"],
                vec!["3"],
                vec!["1", "110", "10"],
                vec!["2", "121", "20"],
                vec!["3", "100", "none"],
                vec!["1", "210", "10"],
                vec!["2", "221", "20"],
                vec!["3", "100", "none"],
                vec!["1", "30", "10"],
                vec!["2", "20", "20"],
                vec!["3", "10", "none"],
                vec!["1"],
                vec!["2"],
                vec!["8154", "The table 'JoinT' is ambiguous."],
            ],
        },
        Scenario {
            name: "output_reads_every_joined_relation",
            setup: "CREATE TABLE OutT (id INT PRIMARY KEY, a INT); INSERT OutT VALUES (1, 1), (2, 2), (3, 3); CREATE TABLE OutS (id INT, c INT); INSERT OutS VALUES (1, 10), (2, 20);",
            query: "UPDATE t SET a = 7 OUTPUT inserted.id, deleted.a, inserted.a FROM OutT t WHERE t.a = 1;
                    UPDATE t SET a = t.a + 1 OUTPUT inserted.id, deleted.a, inserted.a, s.c, s.c + inserted.a AS total FROM OutT t JOIN OutS s ON s.id = t.id;
                    UPDATE t SET a = 0 OUTPUT inserted.*, s.* FROM OutT t LEFT JOIN OutS s ON s.id = t.id WHERE t.id > 1;
                    UPDATE t SET id = t.id + 10 OUTPUT deleted.id, inserted.id, s.c FROM OutT t JOIN OutS s ON s.id = t.id;
                    DECLARE @log TABLE (id INT, c INT); UPDATE OutT SET a = 3 OUTPUT inserted.id, s.c INTO @log FROM OutS s WHERE s.id + 10 = OutT.id; SELECT * FROM @log ORDER BY id;
                    DELETE t OUTPUT deleted.id, s.c FROM OutT t JOIN OutS s ON s.id + 10 = t.id WHERE s.c = 20;
                    WITH d AS (SELECT *, ROW_NUMBER() OVER (ORDER BY id) n FROM OutS) DELETE FROM d OUTPUT deleted.id, deleted.c WHERE n > 1;
                    WITH d (k, v) AS (SELECT id, a FROM OutT) UPDATE d SET v = 50 OUTPUT inserted.k, deleted.v, inserted.v WHERE k = 3;
                    BEGIN TRY EXEC ('UPDATE t SET a = 1 OUTPUT t.a FROM OutT t') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;",
            expected_rows: vec![
                vec!["1", "1", "7"],
                vec!["1", "7", "8", "10", "18"],
                vec!["2", "2", "3", "20", "23"],
                vec!["2", "0", "2", "20"],
                vec!["3", "0", "NULL", "NULL"],
                vec!["1", "11", "10"],
                vec!["2", "12", "20"],
                vec!["11", "10"],
                vec!["12", "20"],
                vec!["12", "20"],
                vec!["2", "20"],
                vec!["3", "0", "50"],
                vec!["4104", "The multi-part identifier \"t.a\" could not be bound."],
            ],
        },
        Scenario {
            name: "triggers_run_for_every_kind_of_target",
            setup: "CREATE TABLE FireT (id INT PRIMARY KEY, a INT); INSERT FireT VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6); CREATE TABLE FireLog (n INT IDENTITY, i INT, d INT);
                    EXEC ('CREATE VIEW FireV AS SELECT id AS k, a AS aa, a * 2 AS dbl FROM FireT'); EXEC ('CREATE VIEW FireW AS SELECT k, aa FROM FireV');
                    EXEC ('CREATE TRIGGER FireTr ON FireT AFTER UPDATE, DELETE AS INSERT FireLog SELECT (SELECT COUNT(*) FROM inserted), (SELECT COUNT(*) FROM deleted)');",
            query: "UPDATE t SET a = 11 FROM FireT t WHERE t.id = 1; UPDATE t SET a = 12 FROM FireT t JOIN FireT u ON u.id = t.id + 1; DELETE t FROM FireT t WHERE t.id = 6;
                    UPDATE FireV SET aa = 13 WHERE k < 3; UPDATE w SET aa = 14 FROM FireW w WHERE w.k = 1; DELETE FireV WHERE k = 5;
                    WITH c AS (SELECT * FROM FireT) UPDATE c SET a = 15 WHERE id = 2; WITH c AS (SELECT * FROM FireT) DELETE c WHERE id = 4; DELETE d FROM (SELECT TOP (1) * FROM FireT ORDER BY id DESC) d;
                    SELECT n, i, d FROM FireLog ORDER BY n; SELECT * FROM FireT ORDER BY id;
                    BEGIN TRY EXEC ('UPDATE t SET a = 1 OUTPUT inserted.a FROM FireT t') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC ('UPDATE FireV SET dbl = 1') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    EXEC ('CREATE TRIGGER FireVt ON FireV INSTEAD OF UPDATE AS INSERT FireLog SELECT k, aa FROM inserted'); UPDATE v SET aa = 99 FROM FireV v WHERE v.k > 0; SELECT i, d FROM FireLog WHERE d = 99 ORDER BY i;
                    BEGIN TRY EXEC ('UPDATE v SET aa = 98 FROM FireV v JOIN FireT t ON t.id = v.k') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;",
            expected_rows: vec![
                vec!["1", "1", "1"],
                vec!["2", "5", "5"],
                vec!["3", "0", "1"],
                vec!["4", "2", "2"],
                vec!["5", "1", "1"],
                vec!["6", "0", "1"],
                vec!["7", "1", "1"],
                vec!["8", "0", "1"],
                vec!["9", "0", "1"],
                vec!["1", "14"],
                vec!["2", "15"],
                vec!["334", "The target table 't' of the DML statement cannot have any enabled triggers if the statement contains an OUTPUT clause without INTO clause."],
                vec!["4406", "Update or insert of view or function 'FireV' failed because it contains a derived or constant field."],
                vec!["1", "99"],
                vec!["2", "99"],
                vec!["414", "UPDATE is not allowed because the statement updates view \"FireV\" which participates in a join and has an INSTEAD OF UPDATE trigger."],
            ],
        },
        Scenario {
            name: "targets_that_cannot_be_updated",
            setup: "CREATE TABLE NoUpT (id INT PRIMARY KEY, a INT); CREATE TABLE NoUpS (id INT, c INT); EXEC ('CREATE VIEW NoUpV AS SELECT t.id, t.a, s.c FROM NoUpT t JOIN NoUpS s ON s.id = t.id');
                    CREATE TABLE NoUpQ (n INT IDENTITY, q VARCHAR(200));
                    INSERT NoUpQ VALUES ('UPDATE NoUpV SET a = 1, c = 2'), ('DELETE NoUpV'), ('DELETE v FROM NoUpV v'), ('WITH c AS (SELECT id, COUNT(*) n FROM NoUpS GROUP BY id) UPDATE c SET n = 1'),
                        ('WITH c AS (SELECT id, COUNT(*) n FROM NoUpS GROUP BY id) DELETE c'), ('WITH c AS (SELECT DISTINCT id FROM NoUpS) DELETE c'),
                        ('UPDATE d SET a = 1 FROM (SELECT DISTINCT id, a FROM NoUpT) d'), ('UPDATE d SET a = 1 FROM (SELECT id, COUNT(*) a FROM NoUpT GROUP BY id) d'),
                        ('DELETE d FROM (SELECT id FROM NoUpT UNION SELECT id FROM NoUpS) d'), ('UPDATE d SET a = 1, c = 2 FROM (SELECT t.a, s.c FROM NoUpT t JOIN NoUpS s ON s.id = t.id) d'),
                        ('UPDATE d SET id = 1 FROM (VALUES (1)) d(id)'), ('UPDATE NoUpV SET zz = 1'), ('UPDATE q SET a = 1 FROM NoUpT t');",
            query: "DECLARE @n INT = 1, @q VARCHAR(200); WHILE @n <= 13 BEGIN SELECT @q = q FROM NoUpQ WHERE n = @n;
                    BEGIN TRY EXEC (@q); SELECT @n, 'no error' END TRY BEGIN CATCH SELECT @n, CONCAT(ERROR_NUMBER(), ' ', ERROR_MESSAGE()) END CATCH; SET @n += 1; END;",
            expected_rows: vec![
                vec!["1", "4405 View or function 'NoUpV' is not updatable because the modification affects multiple base tables."],
                vec!["2", "4405 View or function 'NoUpV' is not updatable because the modification affects multiple base tables."],
                vec!["3", "4405 View or function 'v' is not updatable because the modification affects multiple base tables."],
                vec!["4", "4406 Update or insert of view or function 'c' failed because it contains a derived or constant field."],
                vec!["5", "4403 Cannot update the view or function 'c' because it contains aggregates, or a DISTINCT or GROUP BY clause, or PIVOT or UNPIVOT operator."],
                vec!["6", "4403 Cannot update the view or function 'c' because it contains aggregates, or a DISTINCT or GROUP BY clause, or PIVOT or UNPIVOT operator."],
                vec!["7", "4418 Derived table 'd' is not updatable because it contains aggregates, or a DISTINCT or GROUP BY clause, or PIVOT or UNPIVOT operator."],
                vec!["8", "4421 Derived table 'd' is not updatable because a column of the derived table is derived or constant."],
                vec!["9", "4417 Derived table 'd' is not updatable because the definition contains a UNION operator."],
                vec!["10", "4420 Derived table 'd' is not updatable because the modification affects multiple base tables."],
                vec!["11", "4421 Derived table 'd' is not updatable because a column of the derived table is derived or constant."],
                vec!["12", "207 Invalid column name 'zz'."],
                vec!["13", "208 Invalid object name 'q'."],
            ],
        },
        Scenario {
            name: "merge_reads_ctes_views_and_joined_sources",
            setup: "CREATE TABLE MgT (id INT IDENTITY PRIMARY KEY, k VARCHAR(9) UNIQUE, q INT); INSERT MgT (k, q) VALUES ('a', 1), ('b', 2), ('c', 3); CREATE TABLE MgS (k VARCHAR(9), q INT); INSERT MgS VALUES ('A', 10), ('x', 20), ('y', 30);
                    EXEC ('CREATE VIEW MgV AS SELECT id AS gid, k AS kk, q, q + 1 AS q1 FROM MgT WHERE q >= 10');",
            query: "WITH src AS (SELECT k, SUM(q) AS q FROM MgS GROUP BY k), lim AS (SELECT 15 AS m) MERGE MgT AS t USING src AS s ON t.k = s.k WHEN MATCHED THEN UPDATE SET q = s.q + (SELECT m FROM lim) WHEN NOT MATCHED THEN INSERT (k, q) VALUES (s.k, s.q); SELECT * FROM MgT ORDER BY id;
                    MERGE MgV v USING (VALUES ('a', 1), ('n', 50)) s(k, q) ON v.kk = s.k WHEN MATCHED AND v.q1 = 26 THEN UPDATE SET q = v.q1 + s.q WHEN NOT MATCHED THEN INSERT (kk, q) VALUES (s.k, s.q); SELECT * FROM MgT ORDER BY id;
                    WITH c AS (SELECT * FROM MgT WHERE q < 10) MERGE c USING MgS s ON s.k = c.k WHEN NOT MATCHED BY SOURCE THEN DELETE; SELECT * FROM MgT ORDER BY id;
                    MERGE MgT t USING (MgS s LEFT JOIN MgT g ON g.k = s.k) ON t.k = s.k WHEN MATCHED THEN UPDATE SET q = g.id; SELECT * FROM MgT ORDER BY id;
                    MERGE TOP (2) MgT t USING MgS s ON t.k = s.k WHEN MATCHED THEN UPDATE SET q = 77; SELECT @@ROWCOUNT; SELECT COUNT(*) FROM MgT WHERE q = 77;
                    BEGIN TRY EXEC ('MERGE MgV USING MgS s ON kk = s.k WHEN MATCHED THEN UPDATE SET q1 = 1;') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;",
            expected_rows: vec![
                vec!["1", "a", "25"],
                vec!["2", "b", "2"],
                vec!["3", "c", "3"],
                vec!["4", "x", "20"],
                vec!["5", "y", "30"],
                vec!["1", "a", "27"],
                vec!["2", "b", "2"],
                vec!["3", "c", "3"],
                vec!["4", "x", "20"],
                vec!["5", "y", "30"],
                vec!["6", "n", "50"],
                vec!["1", "a", "27"],
                vec!["4", "x", "20"],
                vec!["5", "y", "30"],
                vec!["6", "n", "50"],
                vec!["1", "a", "1"],
                vec!["4", "x", "4"],
                vec!["5", "y", "5"],
                vec!["6", "n", "50"],
                vec!["2"],
                vec!["2"],
                vec!["4406"],
            ],
        },
    ]
}
