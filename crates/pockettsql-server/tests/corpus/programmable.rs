use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "locks_are_visible_after_a_schema_change",
            setup: "CREATE TABLE dbo.LvT (id INT PRIMARY KEY, n INT);",
            query: "BEGIN TRAN; INSERT dbo.LvT VALUES (1, 1); ALTER TABLE dbo.LvT ADD e INT NULL;
                    SELECT DISTINCT resource_type, request_mode, request_type, request_status, request_owner_type FROM sys.dm_tran_locks WHERE request_session_id = @@SPID AND resource_associated_entity_id = OBJECT_ID('dbo.LvT') AND request_mode = 'Sch-M';
                    SELECT s.status, s.is_user_process, s.open_transaction_count, r.status, r.blocking_session_id, r.wait_type FROM sys.dm_exec_sessions s JOIN sys.dm_exec_requests r ON r.session_id = s.session_id WHERE s.session_id = @@SPID;
                    SELECT RTRIM(status), RTRIM(cmd), blocked, open_tran FROM sys.sysprocesses WHERE spid = @@SPID;
                    ROLLBACK; SELECT COUNT(*) FROM sys.dm_os_waiting_tasks WHERE session_id = @@SPID;",
            expected_rows: vec![
                vec!["OBJECT", "Sch-M", "LOCK", "GRANT", "TRANSACTION"], vec!["running", "1", "1", "running", "0", "NULL"],
                vec!["runnable", "SELECT", "0", "1"], vec!["0"],
            ],
        },
        Scenario {
            name: "object_id_knows_every_kind_of_object",
            setup: "CREATE TABLE dbo.OkP (id INT CONSTRAINT PK_OkP PRIMARY KEY, u INT CONSTRAINT UQ_OkP UNIQUE, n INT CONSTRAINT DF_OkP DEFAULT 5, CONSTRAINT CK_OkP CHECK (n > 0)); CREATE TABLE dbo.OkC (id INT, p INT CONSTRAINT FK_OkC REFERENCES dbo.OkP (id) ON DELETE CASCADE); CREATE SEQUENCE dbo.OkSq; CREATE SYNONYM dbo.OkSy FOR dbo.OkP;",
            query: "SELECT n, k, OBJECT_NAME(OBJECT_ID(n, k)), OBJECT_SCHEMA_NAME(OBJECT_ID('dbo.' + n)), OBJECTPROPERTY(OBJECT_ID(n), 'IsConstraint'), OBJECTPROPERTY(OBJECT_ID(n), 'CnstIsColumn'), OBJECT_ID(n, 'V')
                    FROM (VALUES ('CK_OkP', 'C'), ('DF_OkP', 'D'), ('FK_OkC', 'F'), ('OkP', 'U'), ('OkSq', 'SO'), ('OkSy', 'SN'), ('PK_OkP', 'PK'), ('UQ_OkP', 'UQ')) q(n, k) ORDER BY n;
                    SELECT COUNT(*), COUNT(DISTINCT object_id) FROM sys.objects WHERE name LIKE '%Ok[PCS]%';
                    SELECT OBJECTPROPERTY(OBJECT_ID('OkP'), 'TableHasForeignRef'), OBJECTPROPERTY(OBJECT_ID('FK_OkC'), 'CnstIsDeleteCascade'), OBJECT_NAME(OBJECT_ID('OkP'), 9999);
                    IF OBJECT_ID('FK_OkC', 'F') IS NOT NULL ALTER TABLE dbo.OkC DROP CONSTRAINT FK_OkC;
                    SELECT OBJECT_ID('FK_OkC');",
            expected_rows: vec![
                vec!["CK_OkP", "C", "CK_OkP", "dbo", "1", "1", "NULL"], vec!["DF_OkP", "D", "DF_OkP", "dbo", "1", "1", "NULL"],
                vec!["FK_OkC", "F", "FK_OkC", "dbo", "1", "1", "NULL"], vec!["OkP", "U", "OkP", "dbo", "0", "NULL", "NULL"],
                vec!["OkSq", "SO", "OkSq", "dbo", "0", "NULL", "NULL"], vec!["OkSy", "SN", "OkSy", "dbo", "0", "NULL", "NULL"],
                vec!["PK_OkP", "PK", "PK_OkP", "dbo", "1", "0", "NULL"], vec!["UQ_OkP", "UQ", "UQ_OkP", "dbo", "1", "0", "NULL"],
                vec!["9", "9"], vec!["1", "1", "NULL"], vec!["NULL"],
            ],
        },
        Scenario {
            name: "checkident_sets_the_counter",
            setup: "CREATE TABLE dbo.CiA (id INT IDENTITY PRIMARY KEY, n INT); CREATE TABLE dbo.CiB (id INT IDENTITY(10, -5), n INT);",
            query: "DBCC CHECKIDENT('dbo.CiA', RESEED, 0) WITH NO_INFOMSGS; INSERT dbo.CiA (n) VALUES (1), (2); SELECT id FROM dbo.CiA ORDER BY id;
                    DELETE dbo.CiA; DBCC CHECKIDENT('dbo.CiA', RESEED, 0) WITH NO_INFOMSGS; INSERT dbo.CiA (n) VALUES (1); SELECT id FROM dbo.CiA;
                    TRUNCATE TABLE dbo.CiA; DBCC CHECKIDENT('dbo.CiA', RESEED, 1) WITH NO_INFOMSGS; INSERT dbo.CiA (n) VALUES (1); SELECT id FROM dbo.CiA;
                    SET IDENTITY_INSERT dbo.CiA ON; INSERT dbo.CiA (id, n) VALUES (50, 1); SET IDENTITY_INSERT dbo.CiA OFF;
                    DECLARE @n INT = 3; DBCC CHECKIDENT('dbo.CiA', RESEED, @n) WITH NO_INFOMSGS; INSERT dbo.CiA (n) VALUES (1);
                    DBCC CHECKIDENT('dbo.CiA') WITH NO_INFOMSGS; INSERT dbo.CiA (n) VALUES (1); SELECT id FROM dbo.CiA ORDER BY id;
                    DBCC CHECKIDENT('dbo.CiA', RESEED, -4) WITH NO_INFOMSGS; INSERT dbo.CiA (n) VALUES (1); SELECT MIN(id) FROM dbo.CiA;
                    INSERT dbo.CiB (n) VALUES (1), (1); DBCC CHECKIDENT('dbo.CiB', RESEED, 100) WITH NO_INFOMSGS; DBCC CHECKIDENT('dbo.CiB') WITH NO_INFOMSGS; INSERT dbo.CiB (n) VALUES (1); SELECT id FROM dbo.CiB ORDER BY id;",
            expected_rows: vec![
                vec!["0"], vec!["1"], vec!["1"], vec!["1"], vec!["1"], vec!["4"], vec!["50"], vec!["51"], vec!["-3"],
                vec!["0"], vec!["5"], vec!["10"],
            ],
        },
        Scenario {
            name: "dependencies_come_from_the_statements",
            setup: "CREATE TABLE dbo.DpT (id INT PRIMARY KEY, nm VARCHAR(20), CONSTRAINT CK_DpT CHECK (id > 0)); CREATE TABLE dbo.DpTt (id INT, w AS id + 1); CREATE TYPE dbo.DpTy AS TABLE (i INT);
GO
CREATE FUNCTION dbo.DpF(@a INT) RETURNS INT AS BEGIN RETURN 1 END
GO
CREATE VIEW dbo.DpV AS SELECT id FROM DpT
GO
CREATE PROC dbo.DpP @x dbo.DpTy READONLY AS BEGIN TRY WITH c AS (SELECT id FROM dbo.DpV) SELECT dbo.DpF(id) FROM c END TRY BEGIN CATCH EXEC DpQ END CATCH; SELECT i INTO #z FROM @x; EXEC ('SELECT * FROM dbo.DpT'); UPDATE q SET id = 1 FROM dbo.DpTt q; SELECT 'dbo.DpT' FROM sys.objects;",
            query: "SELECT OBJECT_NAME(referencing_id), referencing_minor_id, referenced_class, referenced_schema_name, referenced_entity_name, OBJECT_NAME(referenced_id), referenced_minor_id, is_schema_bound_reference, is_caller_dependent, is_ambiguous
                    FROM sys.sql_expression_dependencies WHERE OBJECT_NAME(referencing_id) IN ('DpP', 'DpV', 'CK_DpT', 'DpTt') ORDER BY 1, 5;
                    SELECT referencing_entity_name FROM sys.dm_sql_referencing_entities('dbo.DpT', 'OBJECT') ORDER BY 1;
                    SELECT referencing_entity_name FROM sys.dm_sql_referencing_entities('dbo.DpTy', 'TYPE');",
            expected_rows: vec![
                vec!["CK_DpT", "0", "1", "dbo", "DpT", "DpT", "1", "1", "0", "0"],
                vec!["DpP", "0", "1", "dbo", "DpF", "DpF", "0", "0", "0", "1"], vec!["DpP", "0", "1", "NULL", "DpQ", "NULL", "0", "0", "1", "0"],
                vec!["DpP", "0", "1", "dbo", "DpTt", "DpTt", "0", "0", "0", "0"], vec!["DpP", "0", "6", "dbo", "DpTy", "NULL", "0", "0", "0", "0"],
                vec!["DpP", "0", "1", "dbo", "DpV", "DpV", "0", "0", "0", "0"],
                vec!["DpTt", "2", "1", "dbo", "DpTt", "DpTt", "1", "1", "0", "0"],
                vec!["DpV", "0", "1", "NULL", "DpT", "DpT", "0", "0", "0", "0"],
                vec!["CK_DpT"], vec!["DpV"], vec!["DpP"],
            ],
        },
        Scenario {
            name: "the_running_text_and_temporary_columns_are_visible",
            setup: "CREATE PROC dbo.RtP AS SELECT OBJECT_NAME(x.objectid), x.number, LEFT(x.text, 19) FROM sys.dm_exec_requests r CROSS APPLY sys.dm_exec_sql_text(r.sql_handle) x WHERE r.session_id = @@SPID",
            query: "SELECT x.objectid, x.encrypted, LEFT(x.text, 8) FROM sys.dm_exec_requests r CROSS APPLY sys.dm_exec_sql_text(r.sql_handle) x WHERE r.session_id = @@SPID;
                    EXEC dbo.RtP; SELECT event_type, parameters FROM sys.dm_exec_input_buffer(@@SPID, 0);
                    CREATE TABLE #RtU (a INT IDENTITY, b VARCHAR(9), c DECIMAL(9, 3) NOT NULL);
                    SELECT c.name, TYPE_NAME(c.system_type_id), c.max_length, c.is_nullable, c.is_identity FROM tempdb.sys.columns c WHERE c.object_id = OBJECT_ID('tempdb..#RtU') ORDER BY c.column_id;
                    SELECT COUNT(*) FROM tempdb.sys.tables WHERE name LIKE '#RtU%';
                    DROP TABLE #RtU; SELECT COUNT(*) FROM tempdb.sys.tables WHERE name LIKE '#RtU%';",
            expected_rows: vec![
                vec!["NULL", "0", "SELECT x"], vec!["RtP", "1", "CREATE PROC dbo.RtP"], vec!["Language Event", "0"],
                vec!["a", "int", "4", "0", "1"], vec!["b", "varchar", "9", "1", "0"], vec!["c", "decimal", "5", "0", "0"],
                vec!["1"], vec!["0"],
            ],
        },
        Scenario {
            name: "tables_in_functions_have_their_rules",
            setup: "CREATE TABLE dbo.FtK (k INT); INSERT dbo.FtK VALUES (1), (2);
GO
CREATE FUNCTION dbo.FtRows(@p INT) RETURNS @r TABLE (n INT IDENTITY(5, 2) PRIMARY KEY, v INT DEFAULT 9, w AS v * 2, u INT NOT NULL) AS BEGIN INSERT @r (u) VALUES (@p); INSERT @r (v, u) SELECT k, k FROM dbo.FtK; UPDATE @r SET v = v + n WHERE n > 5; DELETE @r WHERE n = 7; INSERT @r (u) VALUES (0); RETURN END
GO
CREATE FUNCTION dbo.FtOutput(@p INT) RETURNS @r TABLE (v INT, w VARCHAR(9)) AS BEGIN DECLARE @o TABLE (a INT, b VARCHAR(9)); INSERT @r OUTPUT inserted.v, 'i' INTO @o VALUES (1, 'x'), (2, 'y'); UPDATE @r SET w = 'z' OUTPUT deleted.v, deleted.w INTO @o WHERE v = 2; DELETE @r OUTPUT deleted.v, 'd' INTO @o WHERE v = 1; INSERT @r SELECT a * 10, b FROM @o; RETURN END
GO
CREATE FUNCTION dbo.FtTypes(@p INT) RETURNS VARCHAR(200) AS BEGIN DECLARE @t TABLE (d DATETIME, f FLOAT, e DECIMAL(9, 3), s SMALLINT, c CHAR(4), a VARCHAR(5)); INSERT @t VALUES ('2024-01-02', 1.5, 1.25, 3, 'b', 'A'); DECLARE @s VARCHAR(200); SELECT @s = CONCAT(d + 1, '|', f / 3, '|', e / 2, '|', s / 2, '|', DATALENGTH(a), DATALENGTH(c)) FROM @t; RETURN @s END
GO
CREATE FUNCTION dbo.FtFail(@p INT) RETURNS @r TABLE (u INT UNIQUE, c VARCHAR(3) CHECK (c <> 'x'), q INT NOT NULL) AS BEGIN IF @p = 1 INSERT @r VALUES (1, 'abcd', 1); IF @p = 2 INSERT @r VALUES (1, 'a', 1), (1, 'b', 1); IF @p = 3 INSERT @r VALUES (1, 'x', 1); IF @p = 4 INSERT @r VALUES (1, 'a', NULL); IF @p = 5 INSERT @r VALUES (1 / (@p - 5), 'a', 1); RETURN END",
            query: "SELECT b.k, f.* FROM dbo.FtK b CROSS APPLY dbo.FtRows(b.k) f ORDER BY 1, 2;
                    SELECT f.* FROM dbo.FtK b CROSS APPLY dbo.FtOutput(b.k) f WHERE b.k = 1 ORDER BY 1, 2;
                    SELECT dbo.FtTypes(1);
                    DECLARE @i INT = 1;
                    WHILE @i < 6 BEGIN
                        BEGIN TRY SELECT * FROM dbo.FtFail(@i) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                        BEGIN TRY SELECT f.* FROM (SELECT @i AS k) b CROSS APPLY dbo.FtFail(b.k) f END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                        SET @i += 1;
                    END",
            expected_rows: vec![
                vec!["1", "5", "9", "18", "1"], vec!["1", "9", "11", "22", "2"], vec!["1", "11", "9", "18", "0"],
                vec!["2", "5", "9", "18", "2"], vec!["2", "9", "11", "22", "2"], vec!["2", "11", "9", "18", "0"],
                vec!["2", "z"], vec!["10", "d"], vec!["10", "i"], vec!["20", "i"], vec!["20", "y"],
                vec!["Jan  3 2024 12:00AM|0.5|0.625000|1|14"],
                vec!["2628"], vec!["2628"], vec!["2627"], vec!["2627"], vec!["547"], vec!["547"],
                vec!["515"], vec!["515"], vec!["8134"], vec!["8134"],
            ],
        },
        Scenario {
            name: "prog_tvp_and_readonly_proc",
            setup: "CREATE TYPE dbo.ItemList AS TABLE (Id INT NOT NULL, Qty INT NOT NULL);\nGO\nCREATE PROCEDURE dbo.usp_SumItems @Items dbo.ItemList READONLY AS BEGIN SELECT SUM(Qty) AS TotalQty, COUNT(*) AS Cnt FROM @Items; END;",
            query: "DECLARE @t dbo.ItemList; INSERT INTO @t (Id, Qty) VALUES (1, 10), (2, 25); EXEC dbo.usp_SumItems @Items = @t;",
            expected_rows: vec![vec!["35", "2"]],
        },
        Scenario {
            name: "prog_mstvf_multi_statement_tvf",
            setup: "CREATE FUNCTION dbo.fn_SeqRange(@Start INT, @End INT) RETURNS @Out TABLE (N INT, Doubled INT) AS BEGIN DECLARE @i INT = @Start; WHILE @i <= @End BEGIN INSERT INTO @Out (N, Doubled) VALUES (@i, @i * 2); SET @i = @i + 1; END; RETURN; END;",
            query: "SELECT N, Doubled FROM dbo.fn_SeqRange(2, 4) ORDER BY N;",
            expected_rows: vec![vec!["2", "4"], vec!["3", "6"], vec!["4", "8"]],
        },
        Scenario {
            name: "prog_instead_of_trigger_on_table_and_view",
            setup: "CREATE TABLE dbo.SoftItems (Id INT PRIMARY KEY, Name NVARCHAR(30), Deleted BIT NOT NULL DEFAULT 0);\nGO\nINSERT INTO dbo.SoftItems (Id, Name, Deleted) VALUES (1, N'Alpha', 0), (2, N'Beta', 0);\nGO\nCREATE TRIGGER dbo.tr_SoftItems_Del ON dbo.SoftItems INSTEAD OF DELETE AS BEGIN UPDATE s SET Deleted = 1 FROM dbo.SoftItems s JOIN deleted d ON s.Id = d.Id; END;\nGO\nCREATE VIEW dbo.v_ActiveItems AS SELECT Id, Name FROM dbo.SoftItems WHERE Deleted = 0;\nGO\nCREATE TRIGGER dbo.tr_vActive_Ins ON dbo.v_ActiveItems INSTEAD OF INSERT AS BEGIN INSERT INTO dbo.SoftItems (Id, Name, Deleted) SELECT Id, Name, 0 FROM inserted; END;",
            query: "DELETE FROM dbo.SoftItems WHERE Id = 1; INSERT INTO dbo.v_ActiveItems (Id, Name) VALUES (3, N'Gamma'); SELECT Id, Name FROM dbo.v_ActiveItems ORDER BY Id;",
            expected_rows: vec![vec!["2", "Beta"], vec!["3", "Gamma"]],
        },
        Scenario {
            name: "prog_goto_labels_and_nestlevel",
            setup: "CREATE PROCEDURE dbo.usp_InnerNest @Level INT OUTPUT AS BEGIN SET @Level = @@NESTLEVEL; END;\nGO\nCREATE PROCEDURE dbo.usp_OuterNest AS BEGIN DECLARE @L INT; EXEC dbo.usp_InnerNest @Level = @L OUTPUT; SELECT @@NESTLEVEL AS OuterL, @L AS InnerL; END;",
            query: "EXEC dbo.usp_OuterNest;
                DECLARE @x INT = 0;
                SET @x = 1;
                GOTO done;
                SET @x = 99;
                done:
                SELECT @x AS AfterGoto;",
            expected_rows: vec![vec!["1", "2"], vec!["1"]],
        },
        Scenario {
            name: "prog_waitfor_synonym_truncate_dbcc_top",
            setup: "CREATE TABLE dbo.NumsT (Id INT IDENTITY(1,1) PRIMARY KEY, Val INT NOT NULL);\nGO\nINSERT INTO dbo.NumsT (Val) VALUES (10), (20), (30), (40);\nGO\nCREATE SYNONYM dbo.NumsSyn FOR dbo.NumsT;",
            query: "WAITFOR DELAY '00:00:00.010';
                DELETE TOP (1) FROM dbo.NumsT;
                UPDATE TOP (2) dbo.NumsSyn SET Val = Val + 1;
                TRUNCATE TABLE dbo.NumsT;
                INSERT INTO dbo.NumsT (Val) VALUES (77);
                SELECT Id, Val FROM dbo.NumsT;",
            expected_rows: vec![vec!["1", "77"]],
        },
        Scenario {
            name: "prog_dbcc_checkident_and_truncate_fk_error",
            setup: "CREATE TABLE dbo.IdentT (Id INT IDENTITY(1,1) PRIMARY KEY, Name NVARCHAR(20)); INSERT INTO dbo.IdentT (Name) VALUES (N'a');\nGO\nCREATE TABLE dbo.FkRefParent (Id INT PRIMARY KEY); CREATE TABLE dbo.FkRefChild (Id INT PRIMARY KEY, PId INT FOREIGN KEY REFERENCES dbo.FkRefParent(Id));",
            query: "DBCC CHECKIDENT ('dbo.IdentT', RESEED, 50) WITH NO_INFOMSGS;
                INSERT INTO dbo.IdentT (Name) VALUES (N'b');
                SELECT MAX(Id) FROM dbo.IdentT;
                BEGIN TRY TRUNCATE TABLE dbo.FkRefParent; SELECT 0; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH;",
            expected_rows: vec![vec!["51"], vec!["4712"]],
        },
    ]
}
