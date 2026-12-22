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
        Scenario {
            name: "keys_added_to_and_dropped_from_a_table",
            setup: "CREATE TABLE dbo.ky (i INT IDENTITY, a VARCHAR(5) NOT NULL, b INT NULL);
                    INSERT dbo.ky (a, b) VALUES ('x', 1), ('y', 2), ('z', 2);",
            query: "ALTER TABLE dbo.ky ADD CONSTRAINT ky_pk PRIMARY KEY (i);
                    ALTER TABLE dbo.ky ADD CONSTRAINT ky_u UNIQUE (a);
                    BEGIN TRY CREATE UNIQUE INDEX ky_d ON dbo.ky (b) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('ALTER TABLE dbo.ky ADD CONSTRAINT ky_p2 PRIMARY KEY (a)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY DROP INDEX ky_pk ON dbo.ky END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    SELECT name, index_id, type_desc FROM sys.indexes WHERE object_id = OBJECT_ID('dbo.ky') ORDER BY index_id;
                    ALTER TABLE dbo.ky DROP CONSTRAINT ky_pk, CONSTRAINT ky_u, COLUMN b;
                    INSERT dbo.ky (a) VALUES ('x'); ALTER TABLE dbo.ky ADD CONSTRAINT ky_pk PRIMARY KEY NONCLUSTERED (i, a);
                    SELECT i, a, IDENT_CURRENT('dbo.ky') FROM dbo.ky ORDER BY i;",
            expected_rows: vec![
                vec!["1505", "1", "The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for the object name 'dbo.ky' and the index name 'ky_d'. The duplicate key value is (2)."],
                vec!["1750", "0", "Could not create constraint or index. See previous errors."],
                vec!["3723", "4", "An explicit DROP INDEX is not allowed on index 'dbo.ky.ky_pk'. It is being used for PRIMARY KEY constraint enforcement."],
                vec!["ky_pk", "1", "CLUSTERED"],
                vec!["ky_u", "2", "NONCLUSTERED"],
                vec!["1", "x", "4"],
                vec!["2", "y", "4"],
                vec!["3", "z", "4"],
                vec!["4", "x", "4"],
            ],
        },
        Scenario {
            name: "columns_changed_under_their_dependents",
            setup: "CREATE TABLE dbo.cd1 (k VARCHAR(5) NOT NULL CONSTRAINT cd1_pk PRIMARY KEY, v VARCHAR(5) NOT NULL CONSTRAINT cd1_df DEFAULT 'q' CONSTRAINT cd1_ck CHECK (v <> ''), n INT NULL);
                    CREATE INDEX cd1_i ON dbo.cd1 (n);
                    CREATE TABLE dbo.cd2 (k VARCHAR(5) CONSTRAINT cd2_fk REFERENCES dbo.cd1 (k));
                    INSERT dbo.cd1 (k, n) VALUES ('a', 1);
                    INSERT dbo.cd2 VALUES ('a');",
            query: "ALTER TABLE dbo.cd1 ALTER COLUMN v VARCHAR(20) NULL;
                    BEGIN TRY ALTER TABLE dbo.cd1 ALTER COLUMN v INT END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY ALTER TABLE dbo.cd1 ALTER COLUMN n INT NOT NULL END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY ALTER TABLE dbo.cd1 ALTER COLUMN k VARCHAR(9) NOT NULL END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY ALTER TABLE dbo.cd1 DROP COLUMN zz END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY ALTER TABLE dbo.cd1 DROP CONSTRAINT cd1_pk END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    ALTER TABLE dbo.cd1 ADD w INT NOT NULL CONSTRAINT cd1_w DEFAULT 4;
                    DROP INDEX cd1_i ON dbo.cd1; ALTER TABLE dbo.cd1 ALTER COLUMN n BIGINT NOT NULL;
                    INSERT dbo.cd1 (k, n) VALUES ('b', 5000000000); SELECT k, v, n FROM dbo.cd1 ORDER BY k;
                    SELECT name, is_nullable FROM sys.columns WHERE object_id = OBJECT_ID('dbo.cd1') ORDER BY column_id;",
            expected_rows: vec![
                vec!["4922", "9", "ALTER TABLE ALTER COLUMN v failed because one or more objects access this column."],
                vec!["4922", "9", "ALTER TABLE ALTER COLUMN n failed because one or more objects access this column."],
                vec!["4922", "9", "ALTER TABLE ALTER COLUMN k failed because one or more objects access this column."],
                vec!["4924", "1", "ALTER TABLE DROP COLUMN failed because column 'zz' does not exist in table 'cd1'."],
                vec!["3727", "0", "Could not drop constraint. See previous errors."],
                vec!["a", "q", "1"],
                vec!["b", "q", "5000000000"],
                vec!["k", "0"],
                vec!["v", "1"],
                vec!["n", "0"],
                vec!["w", "0"],
            ],
        },
        Scenario {
            name: "foreign_keys_name_what_they_reject",
            setup: "CREATE TABLE dbo.fr1 (a INT NOT NULL PRIMARY KEY, b INT NOT NULL CONSTRAINT fr1_b UNIQUE, c INT NOT NULL, CONSTRAINT fr1_bc UNIQUE (b, c));
                    CREATE TABLE dbo.fr2 (k INT NOT NULL CONSTRAINT fr2_pk PRIMARY KEY, a INT CONSTRAINT fr2_a REFERENCES dbo.fr1, b INT CONSTRAINT fr2_b REFERENCES dbo.fr1 (b), c INT, p INT CONSTRAINT fr2_p REFERENCES dbo.fr2 (k), CONSTRAINT fr2_bc FOREIGN KEY (b, c) REFERENCES dbo.fr1 (b, c));
                    INSERT dbo.fr1 VALUES (1, 1, 1), (2, 2, 2);",
            query: "MERGE dbo.fr2 t USING (VALUES (1, 2), (2, 1)) s (k, p) ON t.k = s.k WHEN NOT MATCHED THEN INSERT (k, p, b) VALUES (s.k, s.p, 2);
                    BEGIN TRY INSERT dbo.fr2 (k, b) VALUES (5, 9) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), '') END CATCH;
                    BEGIN TRY INSERT dbo.fr2 (k, b, c) VALUES (5, 1, 9) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), '') END CATCH;
                    BEGIN TRY UPDATE dbo.fr2 SET a = 9 END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), '') END CATCH;
                    BEGIN TRY INSERT dbo.fr2 (k, p) VALUES (5, 6) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), '') END CATCH;
                    BEGIN TRY DELETE dbo.fr1 WHERE a = 2 END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), '') END CATCH;
                    BEGIN TRY DELETE dbo.fr2 WHERE k = 1 END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), REPLACE(ERROR_MESSAGE(), DB_NAME(), '') END CATCH;
                    MERGE dbo.fr2 t USING (VALUES (1), (2)) s (k) ON t.k = s.k WHEN MATCHED THEN DELETE; SELECT COUNT(*) FROM dbo.fr2;",
            expected_rows: vec![
                vec!["547", "0", "The INSERT statement conflicted with the FOREIGN KEY constraint \"fr2_b\". The conflict occurred in database \"\", table \"dbo.fr1\", column 'b'."],
                vec!["547", "0", "The INSERT statement conflicted with the FOREIGN KEY constraint \"fr2_bc\". The conflict occurred in database \"\", table \"dbo.fr1\"."],
                vec!["547", "0", "The UPDATE statement conflicted with the FOREIGN KEY constraint \"fr2_a\". The conflict occurred in database \"\", table \"dbo.fr1\", column 'a'."],
                vec!["547", "0", "The INSERT statement conflicted with the FOREIGN KEY SAME TABLE constraint \"fr2_p\". The conflict occurred in database \"\", table \"dbo.fr2\", column 'k'."],
                vec!["547", "0", "The DELETE statement conflicted with the REFERENCE constraint \"fr2_b\". The conflict occurred in database \"\", table \"dbo.fr2\", column 'b'."],
                vec!["547", "0", "The DELETE statement conflicted with the SAME TABLE REFERENCE constraint \"fr2_p\". The conflict occurred in database \"\", table \"dbo.fr2\", column 'p'."],
                vec!["0"],
            ],
        },
        Scenario {
            name: "tables_report_invalid_keys",
            setup: "CREATE TABLE dbo.ik (a INT NOT NULL CONSTRAINT ik_pk PRIMARY KEY, b BIGINT, c CHAR(1701));",
            query: "BEGIN TRY EXEC('CREATE TABLE dbo.ik2 (a INT PRIMARY KEY, b INT PRIMARY KEY)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('CREATE TABLE dbo.ik2 (a INT PRIMARY KEY CLUSTERED, b INT UNIQUE CLUSTERED)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('CREATE TABLE dbo.ik2 (a INT, b INT, CONSTRAINT f FOREIGN KEY (a, b) REFERENCES dbo.ik (a))') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('CREATE TABLE dbo.ik2 (a INT CONSTRAINT f REFERENCES dbo.ik (a) CONSTRAINT g REFERENCES dbo.ik (a))') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY CREATE INDEX i ON dbo.ik (c) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC('CREATE INDEX i ON dbo.ik (b) INCLUDE (b)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY ALTER TABLE dbo.ik NOCHECK CONSTRAINT zz END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                    BEGIN TRY ALTER TABLE dbo.ik DROP CONSTRAINT zz END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;",
            expected_rows: vec![
                vec!["8110", "0", "Cannot add multiple PRIMARY KEY constraints to table 'dbo.ik2'."],
                vec!["8112", "0", "Cannot add more than one clustered index for constraints on table 'dbo.ik2'."],
                vec!["8139", "0", "Number of referencing columns in foreign key differs from number of referenced columns, table 'dbo.ik2'."],
                vec!["8148", "0", "More than one column FOREIGN KEY constraint specified for column 'a', table 'dbo.ik2'."],
                vec!["1944", "1", "Index 'i' was not created because the index key size is at least 1701 bytes. The nonclustered index key size cannot exceed 1700 bytes. If the index key includes implicit key columns, the index key size cannot exceed 2600 bytes."],
                vec!["1909", "2", "Cannot use duplicate column names in index. Column name 'b' listed more than once."],
                vec!["4916", "0", "Could not enable or disable the constraint. See previous errors."],
                vec!["3727", "0", "Could not drop constraint. See previous errors."],
            ],
        },
        Scenario {
            name: "tables_declare_their_indexes",
            setup: "CREATE TABLE dbo.inl (a INT NOT NULL PRIMARY KEY NONCLUSTERED, b INT INDEX ix_b UNIQUE, c INT,
                      INDEX ix_ca CLUSTERED (c DESC, a), INDEX ix_f (c) INCLUDE (b) WHERE c > 0);
                    CREATE TYPE dbo.inl_type AS TABLE (a INT, INDEX ix_u UNIQUE (a));
                    INSERT dbo.inl VALUES (1, 1, 5), (2, 2, 6);",
            query: "SELECT i.name, i.type_desc, i.is_unique, i.has_filter, c.name, k.key_ordinal, k.is_descending_key, k.is_included_column
                    FROM sys.indexes i JOIN sys.index_columns k ON k.object_id = i.object_id AND k.index_id = i.index_id
                    JOIN sys.columns c ON c.object_id = k.object_id AND c.column_id = k.column_id
                    WHERE i.object_id = OBJECT_ID('dbo.inl') AND i.is_primary_key = 0 ORDER BY i.name, k.key_ordinal;
                    CREATE TABLE #run (id INT IDENTITY, s NVARCHAR(200));
                    INSERT #run (s) VALUES ('INSERT dbo.inl VALUES (3, 1, 7)'),
                      ('CREATE TABLE #i (a INT, b INT INDEX ix UNIQUE); INSERT #i VALUES (1, 1), (2, 1)'),
                      ('DECLARE @t TABLE (a INT, INDEX ix UNIQUE (a)); INSERT @t VALUES (4), (4)'),
                      ('DECLARE @t dbo.inl_type; INSERT @t VALUES (5), (5)'),
                      ('CREATE TABLE dbo.inl2 (a INT, INDEX i (a), INDEX i (a))'),
                      ('CREATE TABLE dbo.inl2 (a INT, INDEX i CLUSTERED (a), INDEX j CLUSTERED (a))'),
                      ('CREATE TABLE dbo.inl2 (a INT, INDEX i (a, a))');
                    DECLARE @i INT = 1, @s NVARCHAR(200);
                    WHILE @i <= 7 BEGIN
                      SELECT @s = s FROM #run WHERE id = @i;
                      BEGIN TRY EXEC (@s) END TRY
                      BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE() END CATCH;
                      SET @i += 1;
                    END;",
            expected_rows: vec![
                vec!["ix_b", "NONCLUSTERED", "1", "0", "b", "1", "0", "0"],
                vec!["ix_ca", "CLUSTERED", "0", "0", "c", "1", "1", "0"],
                vec!["ix_ca", "CLUSTERED", "0", "0", "a", "2", "0", "0"],
                vec!["ix_f", "NONCLUSTERED", "0", "1", "b", "0", "0", "1"],
                vec!["ix_f", "NONCLUSTERED", "0", "1", "c", "1", "0", "0"],
                vec!["2601", "1", "Cannot insert duplicate key row in object 'dbo.inl' with unique index 'ix_b'. The duplicate key value is (1)."],
                vec!["2601", "1", "Cannot insert duplicate key row in object 'dbo.#i' with unique index 'ix'. The duplicate key value is (1)."],
                vec!["2601", "1", "Cannot insert duplicate key row in object 'dbo.@t' with unique index 'ix'. The duplicate key value is (4)."],
                vec!["2601", "1", "Cannot insert duplicate key row in object 'dbo.@t' with unique index 'ix_u'. The duplicate key value is (5)."],
                vec!["8168", "1", "Cannot create, drop, enable, or disable more than one constraint, column, index, or trigger named 'i' in this context. Duplicate names are not allowed."],
                vec!["8112", "0", "Cannot add more than one clustered index for constraints on table 'dbo.inl2'."],
                vec!["1750", "0", "Could not create constraint or index. See previous errors."],
            ],
        },
        Scenario {
            name: "dynamic_batches_have_their_own_tables",
            setup: "CREATE TYPE dbo.scope_rows AS TABLE (id INT IDENTITY, name NVARCHAR(10), n INT);",
            query: "DECLARE @t TABLE (a INT); INSERT @t VALUES (1);
                    EXEC ('DECLARE @t TABLE (b VARCHAR(5)); INSERT @t VALUES (''x''); SELECT * FROM @t');
                    EXEC ('DECLARE @t TABLE (b VARCHAR(5)); SELECT COUNT(*) FROM @t');
                    SELECT * FROM @t;
                    EXEC ('CREATE TABLE #scope (a INT); INSERT #scope VALUES (2); SELECT * FROM #scope');
                    EXEC ('CREATE TABLE #scope (b INT); SELECT COUNT(*) FROM #scope');
                    SELECT ISNULL(OBJECT_ID('tempdb..#scope'), 0);
                    DECLARE @i INT = 0;
                    WHILE @i < 3 BEGIN DECLARE @w TABLE (a INT); INSERT @w VALUES (@i); SET @i += 1 END;
                    SELECT COUNT(*) FROM @w;
                    DECLARE @r dbo.scope_rows; INSERT @r (name, n) VALUES (N'x', 1), (NULL, 2);
                    EXEC sp_executesql N'SELECT id, name, n + @k FROM @p ORDER BY id', N'@k INT, @p dbo.scope_rows READONLY', @k = 10, @p = @r;
                    EXEC sp_executesql N'EXEC sp_executesql N''SELECT SUM(n) FROM @q'', N''@q dbo.scope_rows READONLY'', @p',
                      N'@p dbo.scope_rows READONLY', @r;
                    SELECT COUNT(*) FROM @r;",
            expected_rows: vec![
                vec!["x"], vec!["0"], vec!["1"], vec!["2"], vec!["0"], vec!["0"], vec!["3"],
                vec!["1", "x", "11"], vec!["2", "NULL", "12"], vec!["3"], vec!["2"],
            ],
        },
        Scenario {
            name: "table_types_keep_their_rules",
            setup: "CREATE TYPE dbo.ruled AS TABLE (a INT NOT NULL DEFAULT (4) CHECK (a > 0), b AS a * 2,
                      c NVARCHAR(5) COLLATE Latin1_General_BIN, d INT IDENTITY(5, 5), CHECK (a < 100));",
            query: "DECLARE @t dbo.ruled; INSERT @t (c) VALUES (N'A'); INSERT @t (a, c) VALUES (7, N'a'), (8, N'b');
                    DELETE @t WHERE a = 7;
                    SELECT * FROM @t ORDER BY d;
                    SELECT COUNT(*) FROM @t WHERE c = N'a';
                    BEGIN TRY INSERT @t (a) VALUES (-1) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY INSERT @t (a) VALUES (100) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    EXEC sp_executesql N'SELECT * FROM @p ORDER BY d', N'@p dbo.ruled READONLY', @t;",
            expected_rows: vec![
                vec!["4", "8", "A", "5"], vec!["8", "16", "b", "15"], vec!["0"], vec!["547"], vec!["547"],
                vec!["4", "8", "A", "5"], vec!["8", "16", "b", "15"],
            ],
        },
    ]
}
