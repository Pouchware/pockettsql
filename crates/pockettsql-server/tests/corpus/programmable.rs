use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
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
