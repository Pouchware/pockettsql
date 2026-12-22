use super::Scenario;

pub fn scenarios(profile: pockettsql_types::SqlServerVersion) -> Vec<Scenario> {
    let latest = profile == pockettsql_types::SqlServerVersion::Sql2025;
    let (missing_index_column, wrong_kind, missing_sequence) = if latest {
        ("Column name 'zz' does not exist in the target table, index or view.", "224", "211")
    } else {
        ("Column name 'zz' does not exist in the target table or view.", "3", "1")
    };
    vec![
        Scenario {
            name: "temporal_system_versioning_insert_update_delete",
            setup: "CREATE TABLE EmpHist (
                        Id INT PRIMARY KEY,
                        Salary INT NOT NULL,
                        SysStart DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                        SysEnd DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                        PERIOD FOR SYSTEM_TIME (SysStart, SysEnd)
                    ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.EmpHistArchive));
                    GO
                    INSERT INTO EmpHist (Id, Salary) VALUES (1, 1000), (2, 2000);
                    WAITFOR DELAY '00:00:00.050';
                    UPDATE EmpHist SET Salary = 1500 WHERE Id = 1;
                    DELETE FROM EmpHist WHERE Id = 2;",
            query: "SELECT COUNT(*) FROM EmpHist;
                    SELECT COUNT(*) FROM EmpHist FOR SYSTEM_TIME ALL WHERE Id = 1;
                    SELECT COUNT(*) FROM EmpHist FOR SYSTEM_TIME ALL WHERE Id = 2;",
            expected_rows: vec![vec!["1"], vec!["2"], vec!["1"]],
        },
        Scenario {
            name: "temporal_versions_use_the_transaction_start",
            setup: "CREATE TABLE TranHist (
                        Id INT PRIMARY KEY,
                        Val INT NOT NULL,
                        SysStart DATETIME2(3) GENERATED ALWAYS AS ROW START NOT NULL,
                        SysEnd DATETIME2(3) GENERATED ALWAYS AS ROW END NOT NULL,
                        PERIOD FOR SYSTEM_TIME (SysStart, SysEnd)
                    ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.TranHistArchive));
                    GO
                    INSERT INTO TranHist (Id, Val) VALUES (1, 1), (2, 2);
                    WAITFOR DELAY '00:00:00.050';
                    BEGIN TRAN;
                    UPDATE TranHist SET Val = 10 WHERE Id = 1;
                    WAITFOR DELAY '00:00:00.050';
                    UPDATE TranHist SET Val = 11 WHERE Id = 1;
                    DELETE FROM TranHist WHERE Id = 2;
                    COMMIT;",
            query: "SELECT COUNT(*), COUNT(DISTINCT SysEnd), SUM(IIF(SysStart = SysEnd, 1, 0)) FROM TranHistArchive;
                    SELECT Id, Val FROM TranHist FOR SYSTEM_TIME ALL ORDER BY Id, Val;
                    SELECT CONVERT(varchar(30), SysEnd, 121) FROM TranHist;",
            expected_rows: vec![vec!["3", "1", "1"], vec!["1", "1"], vec!["1", "11"], vec!["2", "2"], vec!["9999-12-31 23:59:59.999"]],
        },
        Scenario {
            name: "datetime2_variables_equal_columns_at_every_scale",
            setup: "CREATE TABLE StampT (c0 DATETIME2(0), c1 DATETIME2(1), c2 DATETIME2(2), c4 DATETIME2(4), c5 DATETIME2(5), c7 DATETIME2(7), t TIME(1), s SMALLDATETIME);
                    GO
                    INSERT INTO StampT VALUES ('2024-01-01 10:00:01', '2024-01-01 10:00:01.5', '2024-01-01 10:00:01.12', '2024-01-01 10:00:01.1234', '2024-01-01 10:00:01.12', '2024-01-01 10:00:01.1234', '10:00:01.5', '2024-01-01 10:01');",
            query: "DECLARE @v0 DATETIME2(0) = '2024-01-01 10:00:01', @v1 DATETIME2(1) = '2024-01-01 10:00:01.5', @v2 DATETIME2(2) = '2024-01-01 10:00:01.12', @v4 DATETIME2(4) = '2024-01-01 10:00:01.1234', @v5 DATETIME2(5) = '2024-01-01 10:00:01.12', @v7 DATETIME2(7) = '2024-01-01 10:00:01.1234', @t TIME(1) = '10:00:01.5', @s SMALLDATETIME = '2024-01-01 10:01';
                    SELECT COUNT(*) FROM StampT WHERE c0 = @v0 AND c0 = DATEADD(second, 0, @v0); SELECT COUNT(*) FROM StampT WHERE c1 = @v1 AND c1 = DATEADD(second, 0, @v1); SELECT COUNT(*) FROM StampT WHERE c2 = @v2 AND c2 = DATEADD(second, 0, @v2); SELECT COUNT(*) FROM StampT WHERE c4 = @v4 AND c4 = DATEADD(second, 0, @v4); SELECT COUNT(*) FROM StampT WHERE c5 = @v5 AND c5 = DATEADD(second, 0, @v5); SELECT COUNT(*) FROM StampT WHERE c7 = @v7 AND c7 = DATEADD(second, 0, @v7);
                    SELECT COUNT(*) FROM StampT WHERE t = DATEADD(second, 0, @t) AND s = @s AND DATETRUNC(hour, t) = TIMEFROMPARTS(10, 0, 0, 0, 0);",
            expected_rows: vec![vec!["1"], vec!["1"], vec!["1"], vec!["1"], vec!["1"], vec!["1"], vec!["1"]],
        },
        Scenario {
            name: "errors_name_the_line_and_procedure_as_called",
            setup: "",
            query: "EXEC('CREATE PROCEDURE dbo.loc_p @a INT AS
SELECT 7;
SELECT 1 / @a;');
                    BEGIN TRY EXEC dbo.loc_p 0 END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_LINE(), ERROR_PROCEDURE() END CATCH;
                    BEGIN TRY EXEC loc_p END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_LINE(), ERROR_PROCEDURE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('
SELECT 1 WHERE 1 = 1 / 0') END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_LINE(), ISNULL(ERROR_PROCEDURE(), '-') END CATCH;
                    DROP PROCEDURE dbo.loc_p;",
            expected_rows: vec![vec!["7"], vec!["8134", "3", "dbo.loc_p"],
                vec!["201", "0", "loc_p", "Procedure or function 'loc_p' expects parameter '@a', which was not supplied."],
                vec!["8134", "2", "-"]],
        },
        Scenario {
            name: "a_failing_trigger_undoes_its_statement",
            setup: "",
            query: "CREATE TABLE dbo.trg_t (a INT);
                    EXEC('CREATE TRIGGER dbo.trg_r ON dbo.trg_t AFTER INSERT AS
IF EXISTS (SELECT 1 FROM inserted WHERE a = 1) DECLARE @x INT = 1 / 0
IF EXISTS (SELECT 1 FROM inserted WHERE a = 2) ROLLBACK
INSERT dbo.trg_t SELECT a + 20 FROM inserted WHERE a = 2');
                    BEGIN TRY INSERT dbo.trg_t VALUES (1) END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_LINE(), ERROR_PROCEDURE(), @@TRANCOUNT END CATCH;
                    BEGIN TRY INSERT dbo.trg_t VALUES (2) END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), @@TRANCOUNT END CATCH;
                    BEGIN TRAN;
                    BEGIN TRY INSERT dbo.trg_t VALUES (1) END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH;
                    ROLLBACK;
                    INSERT dbo.trg_t VALUES (3);
                    SELECT a FROM dbo.trg_t ORDER BY a;
                    DROP TABLE dbo.trg_t;",
            expected_rows: vec![vec!["8134", "2", "trg_r", "0"], vec!["3609", "0"], vec!["8134", "-1"],
                vec!["3"]],
        },
        Scenario {
            name: "names_of_missing_and_other_objects",
            setup: "CREATE TABLE dbo.nm_t (a INT); EXEC('CREATE PROCEDURE dbo.nm_p AS SELECT 1'); CREATE SEQUENCE dbo.nm_s;",
            query: "CREATE TABLE #run (id INT IDENTITY, s NVARCHAR(200));
                    INSERT #run (s) VALUES ('CREATE TABLE dbo.nm_p (a INT)'), ('CREATE TABLE nosuch.t (a INT)'),
                      ('ALTER VIEW dbo.nm_p AS SELECT 1 a'), ('ALTER PROCEDURE dbo.nosuch AS SELECT 1'),
                      ('ALTER TABLE dbo.nm_t ADD a INT'), ('DROP TABLE dbo.nm_p'), ('DROP TABLE dbo.nosuch'),
                      ('TRUNCATE TABLE dbo.nm_p'), ('CREATE INDEX i ON dbo.nm_t (zz)'), ('EXEC dbo.nm_t'),
                      ('SELECT * FROM dbo.nm_p'), ('SELECT NEXT VALUE FOR dbo.nosuch'), ('SELECT dbo.nosuch(1)'),
                      ('DROP TYPE dbo.nosuch'), ('GRANT SELECT ON SCHEMA::nosuch TO public'), ('OPEN nosuch'),
                      ('KILL 32000'), ('EXEC sp_executesql ''SELECT 1''');
                    DECLARE @i INT = 1, @s NVARCHAR(200);
                    WHILE @i <= 18 BEGIN
                      SELECT @s = s FROM #run WHERE id = @i;
                      BEGIN TRY EXEC (@s) END TRY
                      BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                      SET @i += 1;
                    END;",
            expected_rows: vec![
                vec!["2714", "6", "There is already an object named 'nm_p' in the database."],
                vec!["2760", "1", "The specified schema name \"nosuch\" either does not exist or you do not have permission to use it."],
                vec!["2010", "1", "Cannot perform alter on 'dbo.nm_p' because it is an incompatible object type."],
                vec!["208", "6", "Invalid object name 'dbo.nosuch'."],
                vec!["2705", "4", "Column names in each table must be unique. Column name 'a' in table 'dbo.nm_t' is specified more than once."],
                vec!["3705", "1", "Cannot use DROP TABLE with 'dbo.nm_p' because 'dbo.nm_p' is a procedure. Use DROP PROCEDURE."],
                vec!["3701", "5", "Cannot drop the table 'dbo.nosuch', because it does not exist or you do not have permission."],
                vec!["4708", "2", "Could not truncate object 'dbo.nm_p' because it is not a table."],
                vec!["1911", "1", missing_index_column],
                vec!["2809", "1", "The request for procedure 'nm_t' failed because 'nm_t' is a table object."],
                vec!["208", wrong_kind, "Invalid object name 'dbo.nm_p'."],
                vec!["208", missing_sequence, "Invalid object name 'dbo.nosuch'."],
                vec!["4121", "1", "Cannot find either column \"dbo\" or the user-defined function or aggregate \"dbo.nosuch\", or the name is ambiguous."],
                vec!["218", "1", "Could not find the type 'dbo.nosuch'. Either it does not exist or you do not have the necessary permission."],
                vec!["15151", "1", "Cannot find the schema 'nosuch', because it does not exist or you do not have permission."],
                vec!["16916", "1", "A cursor with the name 'nosuch' does not exist."],
                vec!["6106", "2", "Process ID 32000 is not an active process ID."],
                vec!["214", "2", "Procedure expects parameter '@statement' of type 'ntext/nchar/nvarchar'."]],
        },
        Scenario {
            name: "module_definitions_open_their_batch",
            setup: "",
            query: "BEGIN TRY EXEC('SELECT 1; CREATE VIEW dbo.fs_v AS SELECT 1 a') END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('IF 1 = 1 CREATE VIEW dbo.fs_v AS SELECT 1 a') END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('CREATE VIEW dbo.fs_v AS SELECT 1 a; SELECT 2') END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_MESSAGE() END CATCH;
                    EXEC('CREATE SCHEMA fs CREATE TABLE t (a INT) CREATE VIEW v AS SELECT a FROM fs.t GRANT SELECT ON v TO public');
                    SELECT name FROM sys.objects WHERE schema_id = SCHEMA_ID('fs') ORDER BY name;",
            expected_rows: vec![
                vec!["111", "'CREATE VIEW' must be the first statement in a query batch."],
                vec!["156", "Incorrect syntax near the keyword 'VIEW'."],
                vec!["156", "Incorrect syntax near the keyword 'SELECT'."],
                vec!["t"], vec!["v"]],
        },
        Scenario {
            name: "a_caught_schema_error_dooms_the_transaction",
            setup: "CREATE TABLE dbo.dm_t (a INT);",
            query: "BEGIN TRAN;
                    BEGIN TRY CREATE TABLE dbo.dm_t (a INT) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH;
                    ROLLBACK; BEGIN TRAN;
                    BEGIN TRY CREATE INDEX i ON dbo.dm_t (zz) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH;
                    ROLLBACK; BEGIN TRAN;
                    BEGIN TRY DROP TABLE dbo.nosuch END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH;
                    ROLLBACK; BEGIN TRAN;
                    BEGIN TRY EXEC('BEGIN TRY SELECT * FROM dbo.nosuch END TRY BEGIN CATCH SELECT 0 END CATCH') END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH;
                    ROLLBACK;",
            expected_rows: vec![vec!["2714", "-1"], vec!["1911", "-1"], vec!["3701", "1"], vec!["208", "1"]],
        },
        Scenario {
            name: "schema_permissions_and_set_options_of_modules",
            setup: "CREATE USER sp_u WITHOUT LOGIN; EXEC('CREATE SCHEMA sps'); CREATE TABLE sps.t (a INT); INSERT sps.t VALUES (7);
                    CREATE TABLE dbo.sp_o (a INT);
                    EXEC('CREATE TRIGGER dbo.sp_r ON dbo.sp_o AFTER INSERT AS SET DATEFIRST 3; SELECT @@OPTIONS & 16384');",
            query: "GRANT SELECT ON SCHEMA::sps TO sp_u;
                    EXECUTE AS USER = 'sp_u'; SELECT a FROM sps.t; REVERT;
                    DENY SELECT ON OBJECT::sps.t TO sp_u;
                    BEGIN TRY EXECUTE AS USER = 'sp_u'; EXEC('SELECT a FROM sps.t') END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; REVERT;
                    INSERT dbo.sp_o VALUES (1); SELECT @@DATEFIRST;
                    EXEC('SET DATEFIRST 2'); SELECT @@DATEFIRST;",
            expected_rows: vec![vec!["7"], vec!["229"], vec!["16384"], vec!["7"], vec!["7"]],
        },
        Scenario {
            name: "undeclared_variables_fail_the_whole_batch",
            setup: "",
            query: "CREATE TABLE #log (i INT);
                    BEGIN TRY EXEC('INSERT #log VALUES (1); IF 1 = 0 SELECT @u') END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('INSERT #log VALUES (1); SET @u = 1; DECLARE @u INT') END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('INSERT #log VALUES (1); DELETE FROM @t') END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC sp_executesql N'INSERT #log VALUES (1); DECLARE @p INT', N'@p INT', 1 END TRY
                    BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE() END CATCH;
                    DECLARE @@z INT = 4;
                    SELECT COUNT(*), @@z FROM #log;",
            expected_rows: vec![
                vec!["137", "2", "Must declare the scalar variable \"@u\"."],
                vec!["137", "1", "Must declare the scalar variable \"@u\"."],
                vec!["1087", "2", "Must declare the table variable \"@t\"."],
                vec!["134", "1"], vec!["0", "4"]],
        },
        Scenario {
            name: "binary_values_follow_the_source_type",
            setup: "",
            query: "SELECT CONVERT(VARCHAR(40), CAST(CAST(1.5 AS DECIMAL(2,1)) AS VARBINARY(20)), 1),
                           CONVERT(VARCHAR(40), CAST(CAST(1 AS MONEY) AS VARBINARY(20)), 1),
                           CONVERT(VARCHAR(40), CAST(CAST(70000 AS INT) AS VARBINARY(2)), 1),
                           CONVERT(VARCHAR(40), CAST(CAST('2024-01-01 12:00' AS DATETIME) AS BINARY(10)), 1),
                           CONVERT(VARCHAR(40), CAST(CAST('2024-01-01 12:34:56.7' AS DATETIME2) AS VARBINARY(20)), 1),
                           CONVERT(VARCHAR(40), CAST(CAST(1.5 AS SQL_VARIANT) AS VARBINARY(20)), 1);
                    SELECT CONVERT(VARCHAR(30), CAST(0x07C0E7EF766945460B AS DATETIME2(3)), 126),
                           CAST(CAST(0x020100010F000000 AS DECIMAL(9,2)) AS VARCHAR(20));
                    CREATE TABLE #b (b VARBINARY(8), n INT, v VARCHAR(9));
                    INSERT INTO #b SELECT 6, 6, 'A';
                    SELECT COUNT(*) FROM #b WHERE b = n AND n = 0x06 AND v = 0x41 AND b IN (6, 7) AND b + 1 = 7;
                    SELECT 0x01 UNION ALL SELECT 2;
                    SELECT CASE WHEN 1 = 1 THEN 0x05 ELSE 1 END;",
            expected_rows: vec![vec!["0x020100010F000000", "0x0000000000002710", "0x1170", "0x00000000B0EA00C5C100",
                "0x07C0E7EF766945460B", "0x020100010F000000"], vec!["2024-01-01T12:34:56.700", "1.50"], vec!["1"],
                vec!["1"], vec!["2"], vec!["5"]],
        },
        Scenario {
            name: "update_assigns_variables_row_by_row",
            setup: "",
            query: "CREATE TABLE #r (id VARCHAR(3) PRIMARY KEY, a INT DEFAULT 7, total INT);
                    INSERT INTO #r VALUES ('c', 30, 0), ('a', 10, 0), ('b', 20, 0);
                    DECLARE @x INT = 0, @n INT = 0;
                    UPDATE #r SET total = @x, @x = @x + a, @n = @n + 1;
                    SELECT id, total, @x, @n FROM #r ORDER BY id;
                    UPDATE #r SET @x = total = total - a WHERE id <> 'c';
                    SELECT id, total, @x FROM #r ORDER BY id;
                    BEGIN TRY UPDATE #r SET @x = 100 / (a - 20) END TRY BEGIN CATCH SELECT @x, ERROR_NUMBER() END CATCH;
                    UPDATE #r SET @n = a = DEFAULT;
                    SELECT @n, SUM(a) FROM #r;",
            expected_rows: vec![vec!["a", "10", "60", "3"], vec!["b", "30", "60", "3"], vec!["c", "60", "60", "3"],
                vec!["a", "0", "10"], vec!["b", "10", "10"], vec!["c", "60", "10"], vec!["-10", "8134"], vec!["7", "21"]],
        },
        Scenario {
            name: "alter_table_changes_a_temporary_table",
            setup: "",
            query: "CREATE TABLE #a (i INT IDENTITY(1, 1), b VARCHAR(5), c INT CONSTRAINT df_c DEFAULT 4);
                    INSERT INTO #a (b) VALUES ('1'), ('2'), ('3');
                    DELETE FROM #a WHERE i = 3;
                    CREATE UNIQUE INDEX ux_b ON #a (b);
                    ALTER TABLE #a ADD d DATETIME2(0) NOT NULL DEFAULT '2024-01-01', e AS i * 10, f INT DEFAULT 6;
                    ALTER TABLE #a DROP CONSTRAINT df_c;
                    ALTER TABLE #a DROP COLUMN c;
                    ALTER TABLE #a ALTER COLUMN b VARCHAR(20);
                    ALTER TABLE #a ADD CONSTRAINT pk_a PRIMARY KEY (i);
                    INSERT INTO #a (b) VALUES ('longer than five');
                    SELECT i, b, CONVERT(VARCHAR(10), d, 23), e, ISNULL(f, -1) FROM #a ORDER BY i;
                    BEGIN TRAN; ALTER TABLE #a DROP COLUMN e; ALTER TABLE #a ADD g INT; ROLLBACK;
                    SELECT SUM(e) FROM #a;",
            expected_rows: vec![vec!["1", "1", "2024-01-01", "10", "-1"], vec!["2", "2", "2024-01-01", "20", "-1"],
                vec!["4", "longer than five", "2024-01-01", "40", "6"], vec!["70"]],
        },
        Scenario {
            name: "temp_table_defaults_take_the_column_type",
            setup: "",
            query: "CREATE TABLE #d (i INT, a INT DEFAULT 1.7, b DECIMAL(9,2) DEFAULT 1.239, c CHAR(4) DEFAULT 'a', d DATETIME DEFAULT '2024-01-01 10:00:00.005', e DATETIME2(2) DEFAULT '20240101', f AS i * 1.5);
                    INSERT INTO #d (i) VALUES (1);
                    SELECT a, b, DATALENGTH(c), CONVERT(VARCHAR(30), d, 121), IIF(e = '2024-01-01', 1, 0), f FROM #d;",
            expected_rows: vec![vec!["1", "1.24", "4", "2024-01-01 10:00:00.007", "1", "1.5"]],
        },
        Scenario {
            name: "clock_is_constant_within_a_statement",
            setup: "CREATE TABLE ClockT (i INT IDENTITY PRIMARY KEY, d DATETIME2 DEFAULT SYSDATETIME(), g DATETIME DEFAULT GETDATE());",
            query: "INSERT INTO ClockT (d) SELECT SYSDATETIME() FROM (VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10)) a(x) CROSS JOIN (VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10)) b(x) CROSS JOIN (VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10)) c(x);
                    SELECT COUNT(*), COUNT(DISTINCT d), COUNT(DISTINCT g) FROM ClockT;
                    DECLARE @end DATETIME2 = DATEADD(ms, 30, SYSDATETIME()), @n INT = 0;
                    WHILE SYSDATETIME() < @end SET @n = 1;
                    SELECT @n, IIF(SYSDATETIME() = SYSDATETIME(), 1, 0);",
            expected_rows: vec![vec!["1000", "1", "1"], vec!["1", "1"]],
        },
        Scenario {
            name: "temporal_for_system_time_as_of_future_past",
            setup: "CREATE TABLE ProdPrice (
                        Id INT PRIMARY KEY,
                        Price INT NOT NULL,
                        ValidFrom DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                        ValidTo DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                        PERIOD FOR SYSTEM_TIME (ValidFrom, ValidTo)
                    ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.ProdPriceHist));
                    GO
                    INSERT INTO ProdPrice (Id, Price) VALUES (1, 50);",
            query: "SELECT COUNT(*) FROM ProdPrice FOR SYSTEM_TIME AS OF '2099-01-01 00:00:00';
                    SELECT COUNT(*) FROM ProdPrice FOR SYSTEM_TIME AS OF '2000-01-01 00:00:00';",
            expected_rows: vec![vec!["1"], vec!["0"]],
        },
        Scenario {
            name: "temporal_for_system_time_between_and_from_to",
            setup: "CREATE TABLE LedgerItem (
                        Id INT PRIMARY KEY,
                        Amt INT NOT NULL,
                        S DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                        E DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                        PERIOD FOR SYSTEM_TIME (S, E)
                    ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.LedgerItemHist));
                    GO
                    INSERT INTO LedgerItem (Id, Amt) VALUES (1, 10);
                    WAITFOR DELAY '00:00:00.020';
                    UPDATE LedgerItem SET Amt = 20 WHERE Id = 1;",
            query: "SELECT COUNT(*) FROM LedgerItem FOR SYSTEM_TIME BETWEEN '2000-01-01' AND '2099-01-01';
                    SELECT COUNT(*) FROM LedgerItem FOR SYSTEM_TIME FROM '2000-01-01' TO '2099-01-01';
                    SELECT COUNT(*) FROM LedgerItem FOR SYSTEM_TIME CONTAINED IN ('2000-01-01', '2099-01-01');",
            expected_rows: vec![vec!["2"], vec!["2"], vec!["1"]],
        },
        Scenario {
            name: "temporal_alter_system_versioning_off_and_on",
            setup: "CREATE TABLE ToggleTemp (
                        Id INT PRIMARY KEY,
                        Val NVARCHAR(20) NOT NULL,
                        SysStart DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                        SysEnd DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                        PERIOD FOR SYSTEM_TIME (SysStart, SysEnd)
                    ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.ToggleTempHist));
                    GO
                    INSERT INTO ToggleTemp (Id, Val) VALUES (1, N'A');
                    ALTER TABLE ToggleTemp SET (SYSTEM_VERSIONING = OFF);
                    INSERT INTO ToggleTemp (Id, Val) VALUES (2, N'B');
                    ALTER TABLE ToggleTemp SET (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.ToggleTempHist));
                    UPDATE ToggleTemp SET Val = N'B2' WHERE Id = 2;",
            query: "SELECT COUNT(*) FROM ToggleTemp;
                    SELECT COUNT(*) FROM dbo.ToggleTempHist;",
            expected_rows: vec![vec!["2"], vec!["1"]],
        },
        Scenario {
            name: "xml_modify_var_insert_into",
            setup: "",
            query: "DECLARE @x XML = N'<root><a/></root>';
                    SET @x.modify('insert <b id=\"2\">hi</b> into (/root)[1]');
                    SELECT @x.value('(/root/b/@id)[1]', 'INT'), @x.value('(/root/b)[1]', 'NVARCHAR(10)')",
            expected_rows: vec![vec!["2", "hi"]],
        },
        Scenario {
            name: "xml_modify_var_insert_as_first_and_last",
            setup: "",
            query: "DECLARE @x XML = N'<list><item>mid</item></list>';
                    SET @x.modify('insert <item>first</item> as first into (/list)[1]');
                    SET @x.modify('insert <item>last</item> as last into (/list)[1]');
                    SELECT @x.value('(/list/item)[1]', 'NVARCHAR(10)'), @x.value('(/list/item)[3]', 'NVARCHAR(10)')",
            expected_rows: vec![vec!["first", "last"]],
        },
        Scenario {
            name: "xml_modify_var_insert_before_after",
            setup: "",
            query: "DECLARE @x XML = N'<doc><mid/></doc>';
                    SET @x.modify('insert <before/> before (/doc/mid)[1]');
                    SET @x.modify('insert <after/> after (/doc/mid)[1]');
                    SELECT @x.value('local-name((/doc/*)[1])', 'NVARCHAR(10)'),
                           @x.value('local-name((/doc/*)[3])', 'NVARCHAR(10)')",
            expected_rows: vec![vec!["before", "after"]],
        },
        Scenario {
            name: "xml_modify_var_replace_value_text_and_attr",
            setup: "",
            query: "DECLARE @x XML = N'<cfg env=\"dev\"><port>80</port></cfg>';
                    SET @x.modify('replace value of (/cfg/@env)[1] with \"prod\"');
                    SET @x.modify('replace value of (/cfg/port/text())[1] with \"443\"');
                    SELECT @x.value('(/cfg/@env)[1]', 'NVARCHAR(10)'), @x.value('(/cfg/port)[1]', 'INT')",
            expected_rows: vec![vec!["prod", "443"]],
        },
        Scenario {
            name: "xml_modify_var_delete_element_and_attr",
            setup: "",
            query: "DECLARE @x XML = N'<root k=\"1\"><keep>ok</keep><drop>bye</drop></root>';
                    SET @x.modify('delete (/root/drop)[1]');
                    SET @x.modify('delete (/root/@k)[1]');
                    SELECT @x.exist('/root/drop'), @x.exist('/root/@k'), @x.value('(/root/keep)[1]', 'NVARCHAR(10)')",
            expected_rows: vec![vec!["0", "0", "ok"]],
        },
        Scenario {
            name: "xml_modify_var_sql_variable",
            setup: "",
            query: "DECLARE @x XML = N'<cfg><host>old</host></cfg>';
                    DECLARE @newHost NVARCHAR(20) = N'api.local';
                    SET @x.modify('replace value of (/cfg/host/text())[1] with sql:variable(\"@newHost\")');
                    SELECT @x.value('(/cfg/host)[1]', 'NVARCHAR(20)')",
            expected_rows: vec![vec!["api.local"]],
        },
        Scenario {
            name: "xml_modify_table_column_update",
            setup: "CREATE TABLE XmlDocs (Id INT PRIMARY KEY, Payload XML NOT NULL);
                    INSERT INTO XmlDocs VALUES
                        (1, N'<order status=\"new\"><total>10</total></order>'),
                        (2, N'<order status=\"new\"><total>20</total></order>');",
            query: "UPDATE XmlDocs SET Payload.modify('replace value of (/order/@status)[1] with \"paid\"') WHERE Id = 1;
                    SELECT Id, Payload.value('(/order/@status)[1]', 'NVARCHAR(10)') FROM XmlDocs ORDER BY Id;",
            expected_rows: vec![vec!["1", "paid"], vec!["2", "new"]],
        },
        Scenario {
            name: "spatial_polygon_intersection_union",
            setup: "",
            query: "DECLARE @a GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 4 0, 4 4, 0 4, 0 0))', 0);
                    DECLARE @b GEOMETRY = geometry::STGeomFromText('POLYGON((2 2, 6 2, 6 6, 2 6, 2 2))', 0);
                    SELECT CAST(ROUND(@a.STIntersection(@b).STArea(), 0) AS INT),
                           CAST(ROUND(@a.STUnion(@b).STArea(), 0) AS INT)",
            expected_rows: vec![vec!["4", "28"]],
        },
        Scenario {
            name: "spatial_polygon_difference_symdifference",
            setup: "",
            query: "DECLARE @a GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 4 0, 4 4, 0 4, 0 0))', 0);
                    DECLARE @b GEOMETRY = geometry::STGeomFromText('POLYGON((2 0, 6 0, 6 4, 2 4, 2 0))', 0);
                    SELECT CAST(ROUND(@a.STDifference(@b).STArea(), 0) AS INT),
                           CAST(ROUND(@a.STSymDifference(@b).STArea(), 0) AS INT)",
            expected_rows: vec![vec!["8", "16"]],
        },
        Scenario {
            name: "spatial_predicates_equals_disjoint",
            setup: "",
            query: "DECLARE @p1 GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))', 0);
                    DECLARE @p2 GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))', 0);
                    DECLARE @p3 GEOMETRY = geometry::STGeomFromText('POLYGON((5 5, 6 5, 6 6, 5 6, 5 5))', 0);
                    SELECT @p1.STEquals(@p2), @p1.STDisjoint(@p3), @p1.STDisjoint(@p2)",
            expected_rows: vec![vec!["1", "1", "0"]],
        },
        Scenario {
            name: "spatial_predicates_touches_overlaps",
            setup: "",
            query: "DECLARE @a GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))', 0);
                    DECLARE @touch GEOMETRY = geometry::STGeomFromText('POLYGON((2 0, 4 0, 4 2, 2 2, 2 0))', 0);
                    DECLARE @ov GEOMETRY = geometry::STGeomFromText('POLYGON((1 1, 3 1, 3 3, 1 3, 1 1))', 0);
                    SELECT @a.STTouches(@touch), @a.STOverlaps(@touch), @a.STOverlaps(@ov)",
            expected_rows: vec![vec!["1", "0", "1"]],
        },
        Scenario {
            name: "spatial_predicates_crosses",
            setup: "",
            query: "DECLARE @l1 GEOMETRY = geometry::STGeomFromText('LINESTRING(0 1, 3 1)', 0);
                    DECLARE @l2 GEOMETRY = geometry::STGeomFromText('LINESTRING(1 0, 1 3)', 0);
                    DECLARE @l3 GEOMETRY = geometry::STGeomFromText('LINESTRING(0 5, 3 5)', 0);
                    SELECT @l1.STCrosses(@l2), @l1.STCrosses(@l3)",
            expected_rows: vec![vec!["1", "0"]],
        },
        Scenario {
            name: "spatial_linestring_start_end_closed_simple",
            setup: "",
            query: "DECLARE @open GEOMETRY = geometry::STGeomFromText('LINESTRING(0 0, 3 4)', 0);
                    DECLARE @closed GEOMETRY = geometry::STGeomFromText('LINESTRING(0 0, 2 0, 2 2, 0 0)', 0);
                    SELECT CAST(@open.STStartPoint().STX AS INT),
                           CAST(@open.STEndPoint().STY AS INT),
                           @open.STIsClosed(),
                           @closed.STIsClosed(),
                           @open.STIsSimple()",
            expected_rows: vec![vec!["0", "4", "0", "1", "1"]],
        },
        Scenario {
            name: "spatial_multipoint_numgeometries_geometryn",
            setup: "",
            query: "DECLARE @mp GEOMETRY = geometry::STGeomFromText('MULTIPOINT((1 2), (5 6), (9 10))', 0);
                    SELECT @mp.STNumGeometries(),
                           CAST(@mp.STGeometryN(2).STX AS INT),
                           CAST(@mp.STGeometryN(2).STY AS INT)",
            expected_rows: vec![vec!["3", "5", "6"]],
        },
        Scenario {
            name: "spatial_polygon_exterior_ring",
            setup: "",
            query: "DECLARE @poly GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 3 0, 3 4, 0 4, 0 0))', 0);
                    SELECT CAST(@poly.STExteriorRing().STLength() AS INT),
                           @poly.STExteriorRing().STIsClosed()",
            expected_rows: vec![vec!["14", "1"]],
        },
        Scenario {
            name: "spatial_within_contains_intersects",
            setup: "",
            query: "DECLARE @outer GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))', 0);
                    DECLARE @inner GEOMETRY = geometry::STGeomFromText('POINT(5 5)', 0);
                    SELECT @inner.STWithin(@outer), @outer.STContains(@inner), @outer.STIntersects(@inner)",
            expected_rows: vec![vec!["1", "1", "1"]],
        },
        Scenario {
            name: "spatial_geography_distance_roundtrip",
            setup: "",
            query: "DECLARE @g1 GEOGRAPHY = geography::STPointFromText('POINT(-122.34900 47.65100)', 4326);
                    DECLARE @g2 GEOGRAPHY = geography::STPointFromText('POINT(-122.34900 47.65100)', 4326);
                    SELECT CAST(@g1.STDistance(@g2) AS INT), @g1.STEquals(@g2)",
            expected_rows: vec![vec!["0", "1"]],
        },
        Scenario {
            name: "xml_nodes_and_cross_apply",
            setup: "",
            query: "DECLARE @x XML = N'<items><item id=\"10\">A</item><item id=\"20\">B</item></items>';
                    SELECT n.value('@id', 'INT') AS Id, n.value('.', 'NVARCHAR(10)') AS Name
                    FROM @x.nodes('/items/item') AS T(n)
                    ORDER BY Id;",
            expected_rows: vec![vec!["10", "A"], vec!["20", "B"]],
        },
        Scenario {
            name: "hidden_period_columns_stay_out_of_stars",
            setup: "CREATE TABLE HpA (Id INT NOT NULL IDENTITY, Name NVARCHAR(20) NULL, PeriodEnd DATETIME2 GENERATED ALWAYS AS ROW END HIDDEN NOT NULL, PeriodStart DATETIME2 GENERATED ALWAYS AS ROW START HIDDEN NOT NULL, CONSTRAINT PK_HpA PRIMARY KEY (Id), PERIOD FOR SYSTEM_TIME (PeriodStart, PeriodEnd)) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.HpAHistory));
                    INSERT HpA VALUES (N'a'), (N'b'); WAITFOR DELAY '00:00:00.020';",
            query: "SELECT * FROM HpA ORDER BY Id; SELECT q.* FROM (SELECT Id, PeriodStart FROM HpA) q ORDER BY Id; UPDATE HpA SET Name = N'c' OUTPUT inserted.*, deleted.Name WHERE Id = 1; DELETE HpA OUTPUT deleted.* WHERE Id = 2; INSERT HpA (Name, PeriodStart) VALUES (N'd', DEFAULT);
                    SELECT Id, Name FROM HpAHistory ORDER BY Id; SELECT * FROM HpA FOR SYSTEM_TIME ALL ORDER BY Id, Name;
                    SELECT name, temporal_type, OBJECT_NAME(history_table_id) FROM sys.tables WHERE name LIKE 'HpA%' ORDER BY name; SELECT name, is_hidden, generated_always_type_desc FROM sys.columns WHERE object_id = OBJECT_ID('HpA') ORDER BY column_id;
                    SELECT period_type_desc, start_column_id, end_column_id FROM sys.periods WHERE object_id = OBJECT_ID('HpA'); SELECT name, type_desc FROM sys.indexes WHERE object_id = OBJECT_ID('HpAHistory');",
            expected_rows: vec![
                vec!["1", "a"],
                vec!["2", "b"],
                vec!["1"],
                vec!["2"],
                vec!["1", "c", "a"],
                vec!["2", "b"],
                vec!["1", "a"],
                vec!["2", "b"],
                vec!["1", "a"],
                vec!["1", "c"],
                vec!["2", "b"],
                vec!["3", "d"],
                vec!["HpA", "2", "HpAHistory"],
                vec!["HpAHistory", "1", "NULL"],
                vec!["Id", "0", "NOT_APPLICABLE"],
                vec!["Name", "0", "NOT_APPLICABLE"],
                vec!["PeriodEnd", "1", "AS_ROW_END"],
                vec!["PeriodStart", "1", "AS_ROW_START"],
                vec!["SYSTEM_TIME_PERIOD", "4", "3"],
                vec!["ix_HpAHistory", "CLUSTERED"],
            ],
        },
        Scenario {
            name: "alter_table_starts_system_versioning",
            setup: "CREATE TABLE HpB (Id INT NOT NULL PRIMARY KEY, V INT NULL); INSERT HpB VALUES (1, 1), (2, 2); ALTER TABLE HpB ADD PeriodEnd DATETIME2 NOT NULL DEFAULT '9999-12-31T23:59:59.9999999', PeriodStart DATETIME2 NOT NULL DEFAULT '0001-01-01T00:00:00.0000000';",
            query: "ALTER TABLE HpB ADD PERIOD FOR SYSTEM_TIME (PeriodStart, PeriodEnd); ALTER TABLE HpB ALTER COLUMN PeriodStart ADD HIDDEN; ALTER TABLE HpB ALTER COLUMN PeriodEnd ADD HIDDEN;
                    ALTER TABLE HpB SET (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.HpBHistory)); EXEC ('UPDATE HpB SET V = 10 WHERE Id = 1; SELECT * FROM HpB ORDER BY Id; SELECT * FROM HpBHistory WHERE PeriodStart > ''0001-01-01''; SELECT Id, V FROM HpBHistory');
                    ALTER TABLE HpB ADD N INT NOT NULL CONSTRAINT DF_HpB_N DEFAULT 7; EXEC sp_rename 'dbo.HpB.V', 'W', 'COLUMN'; EXEC ('UPDATE HpB SET W = 11 WHERE Id = 1; SELECT Id, W, N FROM HpBHistory ORDER BY W');
                    ALTER TABLE HpB DROP CONSTRAINT DF_HpB_N; ALTER TABLE HpB DROP COLUMN N; SELECT name FROM sys.columns WHERE object_id = OBJECT_ID('HpBHistory') ORDER BY column_id;
                    ALTER TABLE HpB SET (SYSTEM_VERSIONING = OFF); ALTER TABLE HpB DROP PERIOD FOR SYSTEM_TIME; SELECT name, is_hidden, generated_always_type FROM sys.columns WHERE object_id = OBJECT_ID('HpB') ORDER BY column_id;",
            expected_rows: vec![
                vec!["1", "10"],
                vec!["2", "2"],
                vec!["1", "1"],
                vec!["1", "1", "7"],
                vec!["1", "10", "7"],
                vec!["Id"],
                vec!["W"],
                vec!["PeriodEnd"],
                vec!["PeriodStart"],
                vec!["Id", "0", "0"],
                vec!["W", "0", "0"],
                vec!["PeriodEnd", "0", "0"],
                vec!["PeriodStart", "0", "0"],
            ],
        },
        Scenario {
            name: "versioned_tables_refuse_unsupported_changes",
            setup: "CREATE TABLE HpC (Id INT PRIMARY KEY, S DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL, E DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL, PERIOD FOR SYSTEM_TIME (S, E)) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.HpCH)); INSERT HpC VALUES (1, DEFAULT, DEFAULT);",
            query: "BEGIN TRY EXEC ('UPDATE HpC SET S = ''2020-01-01''') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; BEGIN TRY EXEC ('INSERT HpC (Id, E) VALUES (2, ''2020-01-01'')') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('INSERT HpCH VALUES (1, ''2020-01-01'', ''2020-01-01'')') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; BEGIN TRY EXEC ('UPDATE HpCH SET Id = 2') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; BEGIN TRY EXEC ('DELETE HpCH') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('TRUNCATE TABLE HpC') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; BEGIN TRY EXEC ('DROP TABLE HpC') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; BEGIN TRY EXEC ('ALTER TABLE HpCH ADD X INT') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    ALTER TABLE HpC SET (SYSTEM_VERSIONING = OFF); BEGIN TRY EXEC ('SELECT * FROM HpC FOR SYSTEM_TIME ALL') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;",
            expected_rows: vec![
                vec!["13537"],
                vec!["13536"],
                vec!["13559"],
                vec!["13561"],
                vec!["13560"],
                vec!["13545"],
                vec!["13552"],
                vec!["13550"],
                vec!["13544"],
            ],
        },
        Scenario {
            name: "generated_foreign_key_names_share_their_length",
            setup: "CREATE TABLE FkP (Id INT PRIMARY KEY); CREATE TABLE FkO (CustomerIdentifier INT REFERENCES FkP (Id), Ab INT REFERENCES FkP (Id)); CREATE TABLE FkOrderDetailLines (ParentIdentifier INT REFERENCES FkP (Id), Ab INT REFERENCES FkP (Id)); CREATE TABLE FkOrders (ParentIdentifier INT REFERENCES FkP (Id));",
            query: "SELECT LEFT(name, LEN(name) - 8) FROM sys.foreign_keys WHERE referenced_object_id = OBJECT_ID('FkP') ORDER BY 1;",
            expected_rows: vec![
                vec!["FK__FkO__Ab__"],
                vec!["FK__FkO__CustomerIde__"],
                vec!["FK__FkOrderDe__Paren__"],
                vec!["FK__FkOrderDetai__Ab__"],
                vec!["FK__FkOrders__Parent__"],
            ],
        },
        Scenario {
            name: "insert_through_views_and_ctes",
            setup: "CREATE TABLE IvA (Id INT IDENTITY PRIMARY KEY, V INT NOT NULL, N NVARCHAR(20) NULL DEFAULT N'd', C AS V * 2); CREATE TABLE IvB (K INT PRIMARY KEY, T INT NULL);
                    EXEC ('CREATE VIEW IvV AS SELECT Id, V AS Val, N FROM IvA'); EXEC ('CREATE VIEW IvW AS SELECT Val AS Z, N FROM IvV'); EXEC ('CREATE VIEW IvJ AS SELECT a.Id, a.V, b.K, b.T FROM IvA a JOIN IvB b ON a.V = b.K');",
            query: "INSERT IvV (Val) VALUES (1); INSERT IvW VALUES (2, N'b'); INSERT IvV (Val) OUTPUT inserted.* VALUES (3); INSERT IvW (Z) OUTPUT inserted.Z, inserted.Z + 1 AS q VALUES (4), (5); INSERT IvJ (V) VALUES (6); INSERT IvJ (K, T) SELECT 7, 8;
                    WITH c (x, y) AS (SELECT K, T FROM IvB) INSERT c (x) OUTPUT inserted.x VALUES (9); WITH c AS (SELECT K, T FROM IvB) INSERT c SELECT K + 100, T FROM c;
                    BEGIN TRY EXEC ('INSERT IvJ (V, K) VALUES (1, 2)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; BEGIN TRY EXEC ('INSERT IvV VALUES (1)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    SELECT Id, V, N, C FROM IvA ORDER BY Id; SELECT K, T FROM IvB ORDER BY K;",
            expected_rows: vec![
                vec!["3", "3", "d"],
                vec!["4", "5"],
                vec!["5", "6"],
                vec!["9"],
                vec!["4405"],
                vec!["213"],
                vec!["1", "1", "d", "2"],
                vec!["2", "2", "b", "4"],
                vec!["3", "3", "d", "6"],
                vec!["4", "4", "d", "8"],
                vec!["5", "5", "d", "10"],
                vec!["6", "6", "d", "12"],
                vec!["7", "8"],
                vec!["9", "NULL"],
                vec!["107", "8"],
                vec!["109", "NULL"],
            ],
        },
        Scenario {
            name: "check_option_keeps_rows_visible",
            setup: "CREATE TABLE CoT (A INT); EXEC ('CREATE VIEW CoV AS SELECT A FROM CoT WHERE A > 5 WITH CHECK OPTION'); EXEC ('CREATE VIEW CoW AS SELECT A FROM CoV WHERE A < 100'); EXEC ('CREATE VIEW CoX AS SELECT A FROM CoW WHERE A < 50 WITH CHECK OPTION');",
            query: "INSERT CoW VALUES (200); INSERT CoX VALUES (20), (30);
                    BEGIN TRY INSERT CoW VALUES (1) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; BEGIN TRY INSERT CoX VALUES (20), (60) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; BEGIN TRY UPDATE CoX SET A = A + 25 END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY MERGE CoX t USING (SELECT 60 x) s ON t.A = s.x WHEN NOT MATCHED THEN INSERT (A) VALUES (x); END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    UPDATE CoX SET A = A + 1; SELECT A FROM CoT ORDER BY A;",
            expected_rows: vec![
                vec!["550"],
                vec!["550"],
                vec!["550"],
                vec!["550"],
                vec!["21"],
                vec!["31"],
                vec!["200"],
            ],
        },
        Scenario {
            name: "views_keep_their_columns_in_the_catalog",
            setup: "CREATE TABLE VcT (A INT NOT NULL, B NVARCHAR(10) NULL, D DECIMAL(9, 2) NULL, F FLOAT(10) NULL, S SYSNAME); EXEC ('CREATE VIEW VcV (X, B, D, F) AS SELECT A, B, D * 2, F FROM VcT'); EXEC ('CREATE VIEW VcW AS SELECT * FROM VcT');",
            query: "SELECT name, column_id, TYPE_NAME(system_type_id), max_length, precision, scale, is_nullable FROM sys.columns WHERE object_id = OBJECT_ID('VcV') ORDER BY column_id;
                    SELECT COLUMN_NAME, DATA_TYPE, IS_NULLABLE FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_NAME = 'VcW' ORDER BY ORDINAL_POSITION; ALTER TABLE VcT ADD Z INT NULL;
                    SELECT COUNT(*) FROM sys.columns WHERE object_id = OBJECT_ID('VcW'); EXEC sp_refreshview 'VcW'; SELECT COUNT(*) FROM sys.columns WHERE object_id = OBJECT_ID('VcW'); SELECT COL_LENGTH('VcV', 'B');
                    CREATE TABLE #c (q SYSNAME, o SYSNAME, t SYSNAME, c SYSNAME, dt SMALLINT, tn SYSNAME, p INT, l INT, s SMALLINT NULL, r SMALLINT NULL, n SMALLINT, rm VARCHAR(254) NULL, d NVARCHAR(4000) NULL, st SMALLINT, ds SMALLINT NULL, oc INT NULL, op INT, nn VARCHAR(254), ss TINYINT);
                    INSERT #c EXEC sp_columns 'VcV'; SELECT t, c, dt, tn, p, l, s, r, n, st, ds, oc, op, nn, ss FROM #c ORDER BY op; DROP VIEW VcV; SELECT COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_NAME = 'VcV';",
            expected_rows: vec![
                vec!["X", "1", "int", "4", "10", "0", "0"],
                vec!["B", "2", "nvarchar", "20", "0", "0", "1"],
                vec!["D", "3", "decimal", "9", "11", "2", "1"],
                vec!["F", "4", "real", "4", "24", "0", "1"],
                vec!["A", "int", "NO"],
                vec!["B", "nvarchar", "YES"],
                vec!["D", "decimal", "YES"],
                vec!["F", "real", "YES"],
                vec!["S", "nvarchar", "NO"],
                vec!["5"],
                vec!["6"],
                vec!["20"],
                vec!["VcV", "X", "4", "int", "10", "4", "0", "10", "0", "4", "NULL", "NULL", "1", "NO", "56"],
                vec!["VcV", "B", "-9", "nvarchar", "10", "20", "NULL", "NULL", "1", "-9", "NULL", "20", "2", "YES", "39"],
                vec!["VcV", "D", "3", "decimal", "11", "13", "2", "10", "1", "3", "NULL", "NULL", "3", "YES", "106"],
                vec!["VcV", "F", "7", "real", "7", "4", "NULL", "10", "1", "7", "NULL", "NULL", "4", "YES", "109"],
                vec!["0"],
            ],
        },
    ]
}
