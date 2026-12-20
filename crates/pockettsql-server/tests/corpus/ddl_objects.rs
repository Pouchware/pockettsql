use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "tx_identity_full_rollback",
            setup: "CREATE TABLE IdGap(id INT IDENTITY(1,1) PRIMARY KEY, v INT);",
            query: "BEGIN TRAN; INSERT IdGap(v) VALUES (10),(20); ROLLBACK; SELECT IDENT_CURRENT('IdGap'); INSERT IdGap(v) VALUES(30); SELECT id,v FROM IdGap;",
            expected_rows: vec![vec!["2"], vec!["3","30"]],
        },
        Scenario {
            name: "tx_identity_savepoint",
            setup: "CREATE TABLE IdSave(id INT IDENTITY(1,1) PRIMARY KEY, v INT);",
            query: "BEGIN TRAN; INSERT IdSave(v) VALUES(1); SAVE TRAN s; INSERT IdSave(v) VALUES(2); ROLLBACK TRAN s; INSERT IdSave(v) VALUES(3); COMMIT; SELECT id,v FROM IdSave ORDER BY id;",
            expected_rows: vec![vec!["1","1"], vec!["3","3"]],
        },
        Scenario {
            name: "tx_identity_initial_seed",
            setup: "CREATE TABLE IdSeed(id INT IDENTITY(100,5) PRIMARY KEY, v INT); CREATE TABLE Plain(v INT);",
            query: "SELECT IDENT_CURRENT('IdSeed'), IDENT_CURRENT('Plain'), IDENT_CURRENT('MissingTable');",
            expected_rows: vec![vec!["100","NULL","NULL"]],
        },
        Scenario {
            name: "tx_sequence_rollback",
            setup: "CREATE SEQUENCE seqGap AS INT START WITH 1 INCREMENT BY 1;",
            query: "BEGIN TRAN; SELECT NEXT VALUE FOR seqGap; ROLLBACK; SELECT NEXT VALUE FOR seqGap;",
            expected_rows: vec![vec!["1"], vec!["2"]],
        },
        Scenario {
            name: "ddl_identity_scope_and_identity_insert",
            setup: "CREATE TABLE IdTbl (Id INT IDENTITY(10, 5) PRIMARY KEY, Name NVARCHAR(20));",
            query: "INSERT INTO IdTbl (Name) VALUES (N'a'); DECLARE @s1 INT = SCOPE_IDENTITY(); SET IDENTITY_INSERT IdTbl ON; INSERT INTO IdTbl (Id, Name) VALUES (100, N'manual'); SET IDENTITY_INSERT IdTbl OFF; INSERT INTO IdTbl (Name) VALUES (N'b'); SELECT @s1 AS FirstId, Id, Name FROM IdTbl ORDER BY Id;",
            expected_rows: vec![
                vec!["10", "10", "a"],
                vec!["10", "100", "manual"],
                vec!["10", "105", "b"],
            ],
        },
        Scenario {
            name: "ddl_foreign_key_cascade_and_set_null",
            setup: "CREATE TABLE ParentFK (Id INT PRIMARY KEY); CREATE TABLE ChildCas (Id INT PRIMARY KEY, PId INT FOREIGN KEY REFERENCES ParentFK(Id) ON DELETE CASCADE); CREATE TABLE ChildNull (Id INT PRIMARY KEY, PId INT NULL FOREIGN KEY REFERENCES ParentFK(Id) ON DELETE SET NULL); INSERT INTO ParentFK VALUES (1), (2); INSERT INTO ChildCas VALUES (10, 1), (20, 2); INSERT INTO ChildNull VALUES (100, 1), (200, 2);",
            query: "DELETE FROM ParentFK WHERE Id = 1; SELECT COUNT(*) FROM ChildCas; SELECT Id, PId FROM ChildNull ORDER BY Id;",
            expected_rows: vec![
                vec!["1"],
                vec!["100", "NULL"],
                vec!["200", "2"],
            ],
        },
        Scenario {
            name: "ddl_check_unique_default_constraints",
            setup: "CREATE TABLE ConstrT (Id INT PRIMARY KEY, Code NVARCHAR(10) NOT NULL CONSTRAINT UQ_CT UNIQUE, Status NVARCHAR(10) NOT NULL CONSTRAINT DF_CT DEFAULT N'NEW', Qty INT NOT NULL CONSTRAINT CK_CT CHECK (Qty > 0));",
            query: "INSERT INTO ConstrT (Id, Code, Qty) VALUES (1, N'A', 3); SELECT Id, Code, Status, Qty FROM ConstrT; BEGIN TRY INSERT INTO ConstrT (Id, Code, Qty) VALUES (2, N'A', 1); END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH;",
            expected_rows: vec![vec!["1", "A", "NEW", "3"], vec!["2627"]],
        },
        Scenario {
            name: "ddl_computed_columns_persisted_and_virtual",
            setup: "CREATE TABLE CompT (Id INT PRIMARY KEY, A INT NOT NULL, B AS (A + 1), C AS (A * 10) PERSISTED); INSERT INTO CompT (Id, A) VALUES (1, 4);",
            query: "SELECT Id, B, C FROM CompT; UPDATE CompT SET A = 7 WHERE Id = 1; SELECT Id, B, C FROM CompT;",
            expected_rows: vec![vec!["1", "5", "40"], vec!["1", "8", "70"]],
        },
        Scenario {
            name: "ddl_alter_table_add_alter_drop",
            setup: "CREATE TABLE AltT (Id INT PRIMARY KEY, Name NVARCHAR(10)); INSERT INTO AltT VALUES (1, N'x');",
            query: "ALTER TABLE AltT ADD Note NVARCHAR(20) NULL;\nGO\nALTER TABLE AltT ADD Score INT NOT NULL DEFAULT 7;\nGO\nUPDATE AltT SET Note = N'hello' WHERE Id = 1;\nGO\nALTER TABLE AltT DROP COLUMN Name;\nGO\nSELECT Id, Note, Score FROM AltT;",
            expected_rows: vec![vec!["1", "hello", "7"]],
        },
        Scenario {
            name: "ddl_sequence_multi_row_and_default",
            setup: "CREATE SEQUENCE dbo.RowSeq START WITH 10 INCREMENT BY 2; CREATE TABLE SeqItems (Id INT PRIMARY KEY DEFAULT (NEXT VALUE FOR dbo.RowSeq), Name NVARCHAR(10));",
            query: "INSERT INTO SeqItems (Name) VALUES (N'first'); INSERT INTO SeqItems (Name) VALUES (N'second'); SELECT Id, Name FROM SeqItems ORDER BY Id; SELECT NEXT VALUE FOR dbo.RowSeq AS SeqVal FROM (VALUES (1), (2)) v(k);",
            expected_rows: vec![
                vec!["10", "first"],
                vec!["12", "second"],
                vec!["14"],
                vec!["16"],
            ],
        },
        Scenario {
            name: "ddl_views_scalar_and_inline_tvf",
            setup: "CREATE TABLE Prods (Id INT PRIMARY KEY, Price INT); INSERT INTO Prods VALUES (1, 10), (2, 25);\nGO\nCREATE VIEW dbo.VProds AS SELECT Id, Price FROM Prods WHERE Price >= 10;\nGO\nCREATE FUNCTION dbo.DoubleIt(@x INT) RETURNS INT AS BEGIN RETURN @x * 2; END;\nGO\nCREATE FUNCTION dbo.FilterProds(@min INT) RETURNS TABLE AS RETURN (SELECT Id, Price FROM Prods WHERE Price >= @min);",
            query: "SELECT v.Id, dbo.DoubleIt(f.Price) AS Dbl FROM dbo.VProds v JOIN dbo.FilterProds(20) f ON v.Id = f.Id ORDER BY v.Id;",
            expected_rows: vec![vec!["2", "50"]],
        },
        Scenario {
            name: "ddl_triggers_after_insert_update_delete",
            setup: "CREATE TABLE TrigSrc (Id INT PRIMARY KEY, V INT); CREATE TABLE TrigAudit (Kind NVARCHAR(10), Id INT, OldV INT NULL, NewV INT NULL);\nGO\nCREATE TRIGGER trg_I ON TrigSrc AFTER INSERT AS BEGIN INSERT INTO TrigAudit SELECT N'I', Id, NULL, V FROM inserted; END;\nGO\nCREATE TRIGGER trg_U ON TrigSrc AFTER UPDATE AS BEGIN INSERT INTO TrigAudit SELECT N'U', i.Id, d.V, i.V FROM inserted i JOIN deleted d ON i.Id = d.Id; END;\nGO\nCREATE TRIGGER trg_D ON TrigSrc AFTER DELETE AS BEGIN INSERT INTO TrigAudit SELECT N'D', Id, V, NULL FROM deleted; END;",
            query: "INSERT INTO TrigSrc VALUES (1, 10); UPDATE TrigSrc SET V = 20 WHERE Id = 1; DELETE FROM TrigSrc WHERE Id = 1; SELECT Kind, Id, OldV, NewV FROM TrigAudit ORDER BY Kind DESC;",
            expected_rows: vec![
                vec!["U", "1", "10", "20"],
                vec!["I", "1", "NULL", "10"],
                vec!["D", "1", "20", "NULL"],
            ],
        },
        Scenario {
            name: "ddl_sp_rename_table_and_column",
            setup: "CREATE TABLE OldTbl (Id INT PRIMARY KEY, OldCol NVARCHAR(10)); INSERT INTO OldTbl VALUES (1, N'ok');",
            query: "EXEC sp_rename N'OldTbl', N'NewTbl'; EXEC sp_rename N'NewTbl.OldCol', N'NewCol', N'COLUMN'; SELECT Id, NewCol FROM NewTbl;",
            expected_rows: vec![vec!["1", "ok"]],
        },
    ]
}
