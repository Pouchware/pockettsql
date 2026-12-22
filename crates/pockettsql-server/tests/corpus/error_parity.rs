use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "misplaced_aggregates_and_windows",
            setup: "",
            query: "CREATE TABLE #m (a INT DEFAULT 5, b INT); INSERT INTO #m VALUES (1, 1);
                    BEGIN TRY EXEC('SELECT a FROM #m WHERE SUM(a) > 1') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    BEGIN TRY EXEC('DELETE #m WHERE COUNT(*) > 1') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    BEGIN TRY EXEC('SELECT x.a FROM #m x JOIN #m y ON MAX(x.a) = y.a') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    BEGIN TRY EXEC('SELECT SUM(a) FROM #m GROUP BY SUM(a)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    BEGIN TRY EXEC('SELECT SUM(SUM(a)) FROM #m') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    BEGIN TRY EXEC('UPDATE #m SET a = SUM(a)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    BEGIN TRY EXEC('INSERT #m VALUES (SUM(1), 1)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    BEGIN TRY EXEC('SELECT a FROM #m WHERE ROW_NUMBER() OVER (ORDER BY a) = 1') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    BEGIN TRY EXEC('SELECT SUM(ROW_NUMBER() OVER (ORDER BY a)) FROM #m') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    BEGIN TRY EXEC('SELECT TOP (SUM(1)) a FROM #m') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE() END CATCH;
                    SELECT 7 FROM #m WHERE a = 9 HAVING COUNT(*) = 0;
                    MERGE #m t USING (VALUES (1, 10), (2, 20)) s (a, k) ON t.a = s.a
                    WHEN MATCHED THEN UPDATE SET a = DEFAULT, b += s.k
                    WHEN NOT MATCHED THEN INSERT (a, b) VALUES (DEFAULT, s.k);
                    SELECT a, b FROM #m ORDER BY b;",
            expected_rows: vec![vec!["147", "15", "1"], vec!["147", "15", "1"], vec!["1015", "15", "1"], vec!["144", "15", "1"], vec!["130", "15", "1"], vec!["157", "15", "1"], vec!["5310", "15", "1"], vec!["4108", "15", "1"], vec!["4109", "15", "1"], vec!["162", "15", "1"], vec!["7"], vec!["5", "11"], vec!["5", "20"]],
        },
        Scenario {
            name: "a_batch_finds_wrong_names_before_it_runs",
            setup: "CREATE TABLE CcT (a INT); CREATE TABLE CcU (a INT, b INT)",
            query: "BEGIN TRY EXEC('INSERT CcT VALUES (1); SELECT nope FROM CcT') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('INSERT CcT VALUES (2); IF 1 = 0 SELECT nope FROM CcT') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('INSERT CcT VALUES (3); SELECT x.a FROM CcT x JOIN CcT y ON y.nope = x.a') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('INSERT CcT VALUES (4); UPDATE CcT SET a = 1 WHERE nope = 1') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('INSERT CcT VALUES (5); DELETE x FROM CcT x WHERE x.nope = 1') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('INSERT CcT VALUES (6); INSERT CcT VALUES (1, 2)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('INSERT CcT VALUES (7); DECLARE @i INT = (SELECT nope FROM CcT)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('INSERT CcT VALUES (8); ALTER TABLE CcT ADD c INT; SELECT c FROM CcT') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('INSERT CcT VALUES (9); BEGIN TRY SELECT nope FROM CcT END TRY BEGIN CATCH SELECT 0 END CATCH') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    SELECT COUNT(*), COL_LENGTH('CcT', 'c') FROM CcT;
                    BEGIN TRY EXEC('INSERT CcT VALUES (10); SELECT nope FROM CcMissing') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('INSERT CcT VALUES (11); CREATE TABLE CcNew (a INT); SELECT nope FROM CcNew') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    SELECT a FROM CcT ORDER BY a;
                    BEGIN TRY EXEC('CREATE PROCEDURE CcP AS SELECT nope FROM CcT') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    EXEC('CREATE PROCEDURE CcQ AS INSERT CcT VALUES (12); SELECT b FROM CcU'); EXEC('ALTER TABLE CcU DROP COLUMN b');
                    BEGIN TRY EXEC CcQ END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    SELECT OBJECT_ID('CcP'), COUNT(*) FROM CcT;",
            expected_rows: vec![
                vec!["207"], vec!["207"], vec!["207"], vec!["207"], vec!["207"], vec!["213"], vec!["207"], vec!["207"], vec!["207"],
                vec!["0", "NULL"], vec!["208"], vec!["207"], vec!["10"], vec!["11"], vec!["207"], vec!["207"], vec!["NULL", "2"],
            ],
        },
        Scenario {
            name: "a_function_call_names_every_argument",
            setup: "EXEC('CREATE FUNCTION dbo.CcI(@a INT, @b INT = 5) RETURNS TABLE AS RETURN SELECT @a AS a, @b AS b');
                    EXEC('CREATE FUNCTION dbo.CcM(@a INT, @b INT = 6) RETURNS @r TABLE (a INT, b INT) AS BEGIN INSERT @r VALUES (@a, @b); RETURN END');
                    EXEC('CREATE FUNCTION dbo.CcS(@a INT, @b INT = 7) RETURNS INT AS BEGIN RETURN @a + @b END')",
            query: "SELECT a, b FROM dbo.CcI(1, DEFAULT); SELECT a, b FROM dbo.CcM(1, DEFAULT); SELECT dbo.CcS(1, DEFAULT);
                    SELECT f.b, g.b FROM (VALUES (1)) v (x) CROSS APPLY dbo.CcI(v.x, DEFAULT) f CROSS APPLY dbo.CcM(v.x, DEFAULT) g;
                    BEGIN TRY EXEC('SELECT * FROM dbo.CcI(1)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('SELECT * FROM dbo.CcM(1)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('SELECT dbo.CcS(1)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('SELECT * FROM dbo.CcI(1, 2, 3)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC('SELECT * FROM dbo.CcI') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;",
            expected_rows: vec![
                vec!["1", "5"], vec!["1", "6"], vec!["8"], vec!["5", "6"], vec!["313"], vec!["313"], vec!["313"], vec!["8144"], vec!["216"],
            ],
        },
        Scenario {
            name: "types_that_do_not_mix_are_refused",
            setup: "",
            query: "BEGIN TRY EXEC('SELECT 1 WHERE CAST(''2024'' AS DATE) = CAST(1 AS INT)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('SELECT CAST(''2024'' AS DATE) + 1') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('SELECT CAST(1 AS BIT) + CAST(1 AS BIT)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('SELECT COALESCE(CAST(1 AS INT), CAST(''2024'' AS DATE))') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('DECLARE @i INT; SET @i = GETDATE()') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('DECLARE @i INT; SELECT @i = NEWID()') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('SELECT -CAST(''5'' AS VARCHAR(5))') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('SELECT DATEADD(DAY, ''1'', GETDATE())') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('SELECT YEAR(NEWID())') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;",
            expected_rows: vec![
                vec!["206", "Operand type clash: date is incompatible with int"],
                vec!["206", "Operand type clash: date is incompatible with int"],
                vec!["402", "The data types bit and bit are incompatible in the add operator."],
                vec!["206", "Operand type clash: int is incompatible with date"],
                vec!["257", "Implicit conversion from data type datetime to int is not allowed. Use the CONVERT function to run this query."],
                vec!["206", "Operand type clash: uniqueidentifier is incompatible with int"],
                vec!["8117", "Operand data type varchar is invalid for minus operator."],
                vec!["8116", "Argument data type varchar is invalid for argument 2 of dateadd function."],
                vec!["206", "Operand type clash: uniqueidentifier is incompatible with datetime"],
            ],
        },
        Scenario {
            name: "a_number_beside_a_datetime_becomes_a_datetime",
            setup: "CREATE TABLE dbo.NumDate (a INT, n DECIMAL(9,2), d DATETIME); INSERT dbo.NumDate VALUES (5, 1.5, '20240102')",
            query: "SELECT CONVERT(VARCHAR(23), COALESCE(a, d), 121), CONVERT(VARCHAR(23), IIF(1 = 1, n, d), 121) FROM dbo.NumDate;
                    SELECT CONVERT(VARCHAR(23), x, 121) FROM (SELECT a FROM dbo.NumDate UNION ALL SELECT d FROM dbo.NumDate) t (x) ORDER BY x;
                    SELECT CONVERT(VARCHAR(23), x, 121) FROM (VALUES (1.5), (CAST('20240101' AS DATETIME))) t (x) ORDER BY x;",
            expected_rows: vec![
                vec!["1900-01-06 00:00:00.000", "1900-01-02 12:00:00.000"],
                vec!["1900-01-06 00:00:00.000"], vec!["2024-01-02 00:00:00.000"],
                vec!["1900-01-02 12:00:00.000"], vec!["2024-01-01 00:00:00.000"],
            ],
        },
        Scenario {
            name: "a_scalar_function_converts_its_values_to_the_declared_types",
            setup: "EXEC('CREATE FUNCTION dbo.TfA(@a VARCHAR(3)) RETURNS VARCHAR(10) AS BEGIN RETURN @a END');
                    EXEC('CREATE FUNCTION dbo.TfB(@a INT, @b INT) RETURNS DECIMAL(9,2) AS BEGIN RETURN @a / @b END');
                    EXEC('CREATE FUNCTION dbo.TfC(@a INT) RETURNS INT AS BEGIN DECLARE @b TINYINT = @a; SET @b = @b / 2; DECLARE @c VARCHAR(2) = ''xyz''; RETURN @b + LEN(@c) END');
                    EXEC('CREATE FUNCTION dbo.TfD(@a CHAR(5)) RETURNS VARCHAR(10) AS BEGIN RETURN ''['' + @a + '']'' END');
                    EXEC('CREATE FUNCTION dbo.TfE(@a UNIQUEIDENTIFIER) RETURNS INT AS BEGIN RETURN CASE WHEN @a = @a THEN 1 ELSE 0 END END')",
            query: "SELECT dbo.TfA('abcdef'), dbo.TfA(12345), dbo.TfB(7.9, 2), dbo.TfC(9), dbo.TfD('ab'), dbo.TfE(NEWID());
                    SELECT SUM(dbo.TfC(x)) FROM (VALUES (1.9), (5.9)) t (x);
                    BEGIN TRY EXEC('SELECT dbo.TfC(CAST(''2024'' AS DATE))') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;",
            expected_rows: vec![
                vec!["abc", "*", "3.00", "6", "[ab   ]", "1"], vec!["6"],
                vec!["206", "Operand type clash: date is incompatible with int"],
            ],
        },
        Scenario {
            name: "text_and_comments_need_an_end",
            setup: "",
            query: "BEGIN TRY EXEC('SELECT 1 /* a /* b */') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('SELECT 1 ''abc') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('SELECT [a]]b') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('SELECT nope FROM sys.objects; SELECT nope2 FROM sys.objects') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;",
            expected_rows: vec![
                vec!["113", "Missing end comment mark '*/'."],
                vec!["105", "Unclosed quotation mark after the character string 'abc'."],
                vec!["105", "Unclosed quotation mark after the character string 'a]b'."],
                vec!["207", "Invalid column name 'nope'."],
            ],
        },
        Scenario {
            name: "err_parity_divide_by_zero",
            setup: "",
            query: "BEGIN TRY SELECT 1 / 0; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![vec!["8134", "16", "1", "Divide by zero error encountered."]],
        },
        Scenario {
            name: "err_parity_cast_conversion_int",
            setup: "",
            query: "BEGIN TRY SELECT CAST(N'not_an_int' AS INT); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![vec![
                "245",
                "16",
                "1",
                "Conversion failed when converting the nvarchar value 'not_an_int' to data type int.",
            ]],
        },
        Scenario {
            name: "err_parity_cast_conversion_date",
            setup: "",
            query: "BEGIN TRY SELECT CAST(N'not_a_date' AS DATE); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![vec![
                "241",
                "16",
                "1",
                "Conversion failed when converting date and/or time from character string.",
            ]],
        },
        Scenario {
            name: "err_parity_cast_conversion_guid",
            setup: "",
            query: "BEGIN TRY SELECT CAST(N'bad-guid' AS UNIQUEIDENTIFIER); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![vec![
                "8169",
                "16",
                "2",
                "Conversion failed when converting from a character string to uniqueidentifier.",
            ]],
        },
        Scenario {
            name: "err_parity_arithmetic_overflow_tinyint",
            setup: "",
            query: "BEGIN TRY SELECT CAST(300 AS TINYINT); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![vec![
                "220",
                "16",
                "2",
                "Arithmetic overflow error for data type tinyint, value = 300.",
            ]],
        },
        Scenario {
            name: "err_parity_negative_length_left_right_substring",
            setup: "",
            query: "DECLARE @neg INT = -1; BEGIN TRY SELECT SUBSTRING(N'abc', 1, @neg); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH; BEGIN TRY SELECT LEFT(N'abc', @neg); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH; BEGIN TRY SELECT RIGHT(N'abc', @neg); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![
                vec![
                    "537",
                    "16",
                    "3",
                    "Invalid length parameter passed to the LEFT or SUBSTRING function.",
                ],
                vec![
                    "537",
                    "16",
                    "3",
                    "Invalid length parameter passed to the LEFT or SUBSTRING function.",
                ],
                vec![
                    "536",
                    "16",
                    "4",
                    "Invalid length parameter passed to the RIGHT function.",
                ],
            ],
        },
        Scenario {
            name: "err_parity_invalid_float_op_sqrt",
            setup: "",
            query: "BEGIN TRY SELECT SQRT(-1.0); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![vec![
                "3623",
                "16",
                "1",
                "An invalid floating point operation occurred.",
            ]],
        },
        Scenario {
            name: "err_parity_datefromparts_invalid",
            setup: "",
            query: "BEGIN TRY SELECT DATEFROMPARTS(2026, 2, 30); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![vec![
                "289",
                "16",
                "1",
                "Cannot construct data type date, some of the arguments have values which are not valid.",
            ]],
        },
        Scenario {
            name: "err_parity_not_null_violation",
            setup: "CREATE TABLE ErrNn (Id INT PRIMARY KEY, Name NVARCHAR(20) NOT NULL);",
            query: "BEGIN TRY INSERT INTO ErrNn (Id, Name) VALUES (1, NULL); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), N'<DB>'); END CATCH;",
            expected_rows: vec![vec![
                "515",
                "16",
                "2",
                "Cannot insert the value NULL into column 'Name', table '<DB>.dbo.ErrNn'; column does not allow nulls. INSERT fails.",
            ]],
        },
        Scenario {
            name: "err_parity_named_output_shared_counter",
            setup: "CREATE TABLE SameDest(id INT IDENTITY(10,2) PRIMARY KEY, k INT);",
            query: "INSERT SameDest OUTPUT inserted.k+100 INTO SameDest(k) VALUES(1),(2);
                SELECT id,k FROM SameDest ORDER BY id; SELECT CAST(SCOPE_IDENTITY() AS INT),CAST(@@IDENTITY AS INT);",
            expected_rows: vec![vec!["10","1"],vec!["12","101"],vec!["14","2"],vec!["16","102"],vec!["16","16"]],
        },
        Scenario {
            name: "err_parity_named_output_scalar_snapshot",
            setup: "CREATE TABLE ScalarSrc(k INT); CREATE TABLE ScalarDest(k INT); INSERT ScalarSrc VALUES(9);",
            query: "INSERT ScalarSrc OUTPUT inserted.k INTO ScalarDest VALUES((SELECT COUNT(*) FROM ScalarSrc)),((SELECT COUNT(*) FROM ScalarSrc));
                SELECT COUNT(*),MIN(k),MAX(k) FROM ScalarDest;",
            expected_rows: vec![vec!["2","1","1"]],
        },
        Scenario {
            name: "err_parity_named_output_self_read",
            setup: "CREATE TABLE FlowSrc(id INT IDENTITY(10,2), k INT); CREATE TABLE FlowDest(id INT IDENTITY(30,5), k INT);",
            query: "INSERT FlowSrc OUTPUT inserted.k+10 INTO FlowDest(k) VALUES(1),(2);
                SELECT CAST(SCOPE_IDENTITY() AS INT),CAST(@@IDENTITY AS INT);
                INSERT FlowSrc OUTPUT inserted.k+10 INTO FlowDest(k) SELECT k+1 FROM FlowSrc;
                SELECT CAST(SCOPE_IDENTITY() AS INT),CAST(@@IDENTITY AS INT);
                SELECT COUNT(*),SUM(id),SUM(k) FROM FlowDest;
                SELECT COUNT(*),SUM(id),SUM(k) FROM FlowSrc;",
            expected_rows: vec![vec!["35","35"],vec!["45","45"],vec!["4","150","48"],vec!["4","52","8"]],
        },
        Scenario {
            name: "err_parity_named_output_prefix",
            setup: "CREATE TABLE OutA(id INT IDENTITY PRIMARY KEY,k INT CONSTRAINT UQ_A UNIQUE); CREATE TABLE OutB(id INT IDENTITY PRIMARY KEY,k INT CONSTRAINT UQ_B UNIQUE); INSERT OutA VALUES(9); INSERT OutB VALUES(8);",
            query: "BEGIN TRY INSERT OutA(k) OUTPUT inserted.k INTO OutB(k) VALUES(1),(9),(3); END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_MESSAGE(),XACT_STATE(); END CATCH;
                INSERT OutA VALUES(5); INSERT OutB VALUES(5);
                BEGIN TRY INSERT OutA(k) OUTPUT inserted.k INTO OutB(k) VALUES(1),(8),(9); END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_MESSAGE(),XACT_STATE(); END CATCH;
                INSERT OutA VALUES(6); INSERT OutB VALUES(6);
                SELECT id,k FROM OutA ORDER BY id; SELECT id,k FROM OutB ORDER BY id;",
            expected_rows: vec![
                vec!["2627","Violation of UNIQUE KEY constraint 'UQ_A'. Cannot insert duplicate key in object 'dbo.OutA'. The duplicate key value is (9).","0"],
                vec!["2627","Violation of UNIQUE KEY constraint 'UQ_B'. Cannot insert duplicate key in object 'dbo.OutB'. The duplicate key value is (8).","0"],
                vec!["1","9"],vec!["4","5"],vec!["7","6"],vec!["1","8"],vec!["3","5"],vec!["6","6"],
            ],
        },
        Scenario {
            name: "err_parity_named_filter_membership",
            setup: "CREATE TABLE ErrFilter(id INT PRIMARY KEY, k INT NULL, active INT); CREATE UNIQUE INDEX UX_Current ON ErrFilter(k) WHERE active=1; INSERT ErrFilter VALUES(1,NULL,1),(2,NULL,0),(3,7,1),(4,7,0);",
            query: "BEGIN TRY UPDATE ErrFilter SET active=1 WHERE id=2; END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_MESSAGE(); END CATCH;
                BEGIN TRY UPDATE ErrFilter SET active=1 WHERE id=4; END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_MESSAGE(); END CATCH;
                SELECT SUM(active) FROM ErrFilter;",
            expected_rows: vec![
                vec!["2601","Cannot insert duplicate key row in object 'dbo.ErrFilter' with unique index 'UX_Current'. The duplicate key value is (<NULL>)."],
                vec!["2601","Cannot insert duplicate key row in object 'dbo.ErrFilter' with unique index 'UX_Current'. The duplicate key value is (7)."],
                vec!["2"],
            ],
        },
        Scenario {
            name: "err_parity_named_identity_initial_collision",
            setup: "CREATE TABLE ErrDown(id INT IDENTITY(20,-3) PRIMARY KEY, k INT UNIQUE); CREATE TABLE ErrUp(id INT IDENTITY PRIMARY KEY, k INT UNIQUE);",
            query: "BEGIN TRY INSERT ErrDown(k) VALUES(1),(1),(2); END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH;
                INSERT ErrDown(k) VALUES(3); SELECT id FROM ErrDown;
                BEGIN TRY INSERT ErrUp(k) VALUES(1),(1),(2); END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH;
                INSERT ErrUp(k) VALUES(3); SELECT id FROM ErrUp;",
            expected_rows: vec![vec!["2627"],vec!["14"],vec!["2627"],vec!["3"]],
        },
        Scenario {
            name: "err_parity_named_identity_prefix",
            setup: "CREATE TABLE ErrId(id INT IDENTITY PRIMARY KEY, k INT, CONSTRAINT UQ_IdKey UNIQUE(k)); INSERT ErrId(k) VALUES(1);",
            query: "BEGIN TRY INSERT ErrId(k) VALUES(2),(1),(3); END TRY BEGIN CATCH SELECT ERROR_NUMBER(),XACT_STATE(); END CATCH;
                INSERT ErrId(k) VALUES(4);
                BEGIN TRAN;
                BEGIN TRY INSERT ErrId(k) VALUES(4),(5),(6); END TRY BEGIN CATCH SELECT ERROR_NUMBER(),XACT_STATE(); END CATCH;
                ROLLBACK; INSERT ErrId(k) VALUES(7); SELECT id,k FROM ErrId ORDER BY id;",
            expected_rows: vec![
                vec!["2627","0"],vec!["2627","1"],vec!["1","1"],vec!["4","4"],vec!["6","7"],
            ],
        },
        Scenario {
            name: "err_parity_named_conflicting_row",
            setup: "CREATE TABLE ErrBatch(k int NULL,n int, CONSTRAINT UQ_Batch UNIQUE(k,n)); INSERT ErrBatch VALUES(1,7),(NULL,8),(2,7);",
            query: "BEGIN TRY INSERT ErrBatch VALUES(3,9),(1,7),(4,10); END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_MESSAGE(),XACT_STATE(); END CATCH;
                BEGIN TRY INSERT ErrBatch SELECT NULL, 4+4; END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_MESSAGE(),XACT_STATE(); END CATCH;
                BEGIN TRY UPDATE ErrBatch SET k=k-1 WHERE k=2; END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_MESSAGE(),XACT_STATE(); END CATCH;
                SELECT COUNT(*),SUM(k),SUM(n) FROM ErrBatch;",
            expected_rows: vec![
                vec!["2627", "Violation of UNIQUE KEY constraint 'UQ_Batch'. Cannot insert duplicate key in object 'dbo.ErrBatch'. The duplicate key value is (1, 7).", "0"],
                vec!["2627", "Violation of UNIQUE KEY constraint 'UQ_Batch'. Cannot insert duplicate key in object 'dbo.ErrBatch'. The duplicate key value is (<NULL>, 8).", "0"],
                vec!["2627", "Violation of UNIQUE KEY constraint 'UQ_Batch'. Cannot insert duplicate key in object 'dbo.ErrBatch'. The duplicate key value is (1, 7).", "0"],
                vec!["3","3","22"],
            ],
        },
        Scenario {
            name: "err_parity_named_nullable_keys",
            setup: "CREATE TABLE ErrKeys(a int NULL,b int,c int NULL, CONSTRAINT UQ_Keys UNIQUE(a,b)); CREATE UNIQUE INDEX UX_Keys ON ErrKeys(c,b) WHERE b>0; INSERT ErrKeys VALUES(NULL,7,3),(1,7,NULL);",
            query: "BEGIN TRY INSERT ErrKeys VALUES(NULL,7,4); END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_SEVERITY(),ERROR_STATE(),ERROR_MESSAGE(); END CATCH; BEGIN TRY INSERT ErrKeys VALUES(2,7,NULL); END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_SEVERITY(),ERROR_STATE(),ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![
                vec!["2627", "14", "1", "Violation of UNIQUE KEY constraint 'UQ_Keys'. Cannot insert duplicate key in object 'dbo.ErrKeys'. The duplicate key value is (<NULL>, 7)."],
                vec!["2601", "14", "1", "Cannot insert duplicate key row in object 'dbo.ErrKeys' with unique index 'UX_Keys'. The duplicate key value is (<NULL>, 7)."],
            ],
        },
        Scenario {
            name: "err_parity_named_pk_uq_idx_violations",
            setup: "CREATE TABLE ErrUniq (Id INT NOT NULL, Code NVARCHAR(10) NOT NULL, Email NVARCHAR(20) NOT NULL, CONSTRAINT PK_ErrUniq PRIMARY KEY (Id), CONSTRAINT UQ_ErrUniq_Code UNIQUE (Code)); CREATE UNIQUE INDEX IX_ErrUniq_Email ON ErrUniq (Email); INSERT INTO ErrUniq VALUES (1, N'A', N'a@x');",
            query: "BEGIN TRY INSERT INTO ErrUniq VALUES (1, N'B', N'b@x'); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH; BEGIN TRY INSERT INTO ErrUniq VALUES (2, N'A', N'b@x'); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH; BEGIN TRY INSERT INTO ErrUniq VALUES (3, N'C', N'a@x'); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![
                vec![
                    "2627",
                    "14",
                    "1",
                    "Violation of PRIMARY KEY constraint 'PK_ErrUniq'. Cannot insert duplicate key in object 'dbo.ErrUniq'. The duplicate key value is (1).",
                ],
                vec![
                    "2627",
                    "14",
                    "1",
                    "Violation of UNIQUE KEY constraint 'UQ_ErrUniq_Code'. Cannot insert duplicate key in object 'dbo.ErrUniq'. The duplicate key value is (A).",
                ],
                vec![
                    "2601",
                    "14",
                    "1",
                    "Cannot insert duplicate key row in object 'dbo.ErrUniq' with unique index 'IX_ErrUniq_Email'. The duplicate key value is (a@x).",
                ],
            ],
        },
        Scenario {
            name: "err_parity_named_check_and_fk_violations",
            setup: "CREATE TABLE ErrParent (Id INT NOT NULL, CONSTRAINT PK_ErrParent PRIMARY KEY (Id)); INSERT INTO ErrParent VALUES (1); CREATE TABLE ErrChild (Id INT NOT NULL, ParentId INT NOT NULL, Qty INT NOT NULL, CONSTRAINT PK_ErrChild PRIMARY KEY (Id), CONSTRAINT FK_ErrChild_Parent FOREIGN KEY (ParentId) REFERENCES ErrParent(Id), CONSTRAINT CK_ErrChild_Qty CHECK (Qty > 0)); INSERT INTO ErrChild VALUES (10, 1, 5);",
            query: "BEGIN TRY INSERT INTO ErrChild VALUES (11, 1, 0); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), N'<DB>'); END CATCH; BEGIN TRY INSERT INTO ErrChild VALUES (12, 99, 1); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), N'<DB>'); END CATCH; BEGIN TRY DELETE FROM ErrParent WHERE Id = 1; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), N'<DB>'); END CATCH;",
            expected_rows: vec![
                vec![
                    "547",
                    "16",
                    "0",
                    "The INSERT statement conflicted with the CHECK constraint \"CK_ErrChild_Qty\". The conflict occurred in database \"<DB>\", table \"dbo.ErrChild\", column 'Qty'.",
                ],
                vec![
                    "547",
                    "16",
                    "0",
                    "The INSERT statement conflicted with the FOREIGN KEY constraint \"FK_ErrChild_Parent\". The conflict occurred in database \"<DB>\", table \"dbo.ErrParent\", column 'Id'.",
                ],
                vec![
                    "547",
                    "16",
                    "0",
                    "The DELETE statement conflicted with the REFERENCE constraint \"FK_ErrChild_Parent\". The conflict occurred in database \"<DB>\", table \"dbo.ErrChild\", column 'ParentId'.",
                ],
            ],
        },
        Scenario {
            name: "err_parity_string_truncation_2019_plus",
            setup: "CREATE TABLE ErrTrunc (Code NVARCHAR(4) NOT NULL);",
            query: "BEGIN TRY INSERT INTO ErrTrunc VALUES (N'abcdef'); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), N'<DB>'); END CATCH;",
            expected_rows: vec![vec![
                "2628",
                "16",
                "1",
                "String or binary data would be truncated in table '<DB>.dbo.ErrTrunc', column 'Code'. Truncated value: 'abcd'.",
            ]],
        },
        Scenario {
            name: "err_parity_string_truncation_legacy_2017",
            setup: "CREATE TABLE ErrTruncLeg (Code NVARCHAR(4) NOT NULL);",
            query: "BEGIN TRY INSERT INTO ErrTruncLeg VALUES (N'abcdef'); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![vec![
                "8152",
                "16",
                "30",
                "String or binary data would be truncated.",
            ]],
        },
        Scenario {
            name: "err_parity_object_exists_drop_missing_exec_tran",
            setup: "CREATE TABLE ErrDupObj (Id INT);",
            query: "BEGIN TRY CREATE TABLE dbo.ErrDupObj (Id INT); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH; BEGIN TRY DROP TABLE dbo.NoSuchTbl; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH; BEGIN TRY EXEC dbo.NoSuchProc; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH; BEGIN TRY COMMIT TRAN; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH; BEGIN TRY ROLLBACK TRAN; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![
                vec![
                    "2714",
                    "16",
                    "6",
                    "There is already an object named 'ErrDupObj' in the database.",
                ],
                vec![
                    "3701",
                    "11",
                    "5",
                    "Cannot drop the table 'dbo.NoSuchTbl', because it does not exist or you do not have permission.",
                ],
                vec![
                    "2812",
                    "16",
                    "62",
                    "Could not find stored procedure 'dbo.NoSuchProc'.",
                ],
                vec![
                    "3902",
                    "16",
                    "1",
                    "The COMMIT TRANSACTION request has no corresponding BEGIN TRANSACTION.",
                ],
                vec![
                    "3903",
                    "16",
                    "1",
                    "The ROLLBACK TRANSACTION request has no corresponding BEGIN TRANSACTION.",
                ],
            ],
        },
        Scenario {
            name: "err_parity_permission_denied_object_db_schema",
            setup: "CREATE USER lowpriv WITHOUT LOGIN; CREATE TABLE dbo.SecretT (Id INT); DENY SELECT ON dbo.SecretT TO lowpriv;",
            query: "EXECUTE AS USER = 'lowpriv'; BEGIN TRY SELECT * FROM dbo.SecretT; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), N'<DB>'); END CATCH; REVERT;",
            expected_rows: vec![vec![
                "229",
                "14",
                "5",
                "The SELECT permission was denied on the object 'SecretT', database '<DB>', schema 'dbo'.",
            ]],
        },
    ]
}
