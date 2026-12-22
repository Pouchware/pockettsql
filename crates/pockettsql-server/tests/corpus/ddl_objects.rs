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
        Scenario {
            name: "generated_constraint_names",
            setup: "CREATE TABLE GenParent (id INT PRIMARY KEY, code INT UNIQUE);
                    CREATE TABLE GenChildTable (id INT NOT NULL PRIMARY KEY, x INT DEFAULT 1 CHECK (x > 0) REFERENCES GenParent (id),
                      long_column INT, CONSTRAINT CK__GenChild__x__0A1B2C3D CHECK (x < 9), CHECK (x < 8), CHECK (x < id),
                      FOREIGN KEY (long_column) REFERENCES GenParent (code));
                    ALTER TABLE GenChildTable ADD z INT DEFAULT 2 CHECK (z > 0);
                    ALTER TABLE GenChildTable ADD CHECK (z < 5), DEFAULT 3 FOR long_column;",
            query: "SELECT CASE WHEN type IN ('PK', 'UQ') THEN LEFT(name, LEN(name) - 16) ELSE LEFT(name, LEN(name) - 8) END AS n,
                      LEN(name), '[' + type + ']'
                    FROM sys.objects WHERE parent_object_id IN (OBJECT_ID('GenChildTable'), OBJECT_ID('GenParent')) ORDER BY 1, 2;
                    SELECT LEFT(name, LEN(name) - 8), parent_column_id, is_system_named
                    FROM sys.check_constraints WHERE parent_object_id = OBJECT_ID('GenChildTable') ORDER BY 1, 3;
                    SELECT SUM(CAST(is_system_named AS INT)) FROM sys.default_constraints WHERE parent_object_id = OBJECT_ID('GenChildTable');
                    SELECT SUM(CAST(is_system_named AS INT)) FROM sys.foreign_keys WHERE parent_object_id = OBJECT_ID('GenChildTable');
                    SELECT SUM(CAST(is_system_named AS INT)) FROM sys.key_constraints WHERE parent_object_id = OBJECT_ID('GenParent');",
            expected_rows: vec![
                vec!["CK__GenChild__x__", "25", "[C ]"],
                vec!["CK__GenChildTable__", "27", "[C ]"],
                vec!["CK__GenChildTable__x__", "30", "[C ]"],
                vec!["CK__GenChildTable__x__", "30", "[C ]"],
                vec!["CK__GenChildTable__z__", "30", "[C ]"],
                vec!["CK__GenChildTable__z__", "30", "[C ]"],
                vec!["DF__GenChildT__long___", "30", "[D ]"],
                vec!["DF__GenChildTable__x__", "30", "[D ]"],
                vec!["DF__GenChildTable__z__", "30", "[D ]"],
                vec!["FK__GenChildT__long___", "30", "[F ]"],
                vec!["FK__GenChildTable__x__", "30", "[F ]"],
                vec!["PK__GenChild__", "30", "[PK]"],
                vec!["PK__GenParen__", "30", "[PK]"],
                vec!["UQ__GenParen__", "30", "[UQ]"],
                vec!["CK__GenChild__x__", "2", "0"],
                vec!["CK__GenChildTable__", "0", "1"],
                vec!["CK__GenChildTable__x__", "2", "1"],
                vec!["CK__GenChildTable__x__", "2", "1"],
                vec!["CK__GenChildTable__z__", "4", "1"],
                vec!["CK__GenChildTable__z__", "4", "1"],
                vec!["3"],
                vec!["2"],
                vec!["2"],
            ],
        },
        Scenario {
            name: "sp_rename_keeps_data_and_rules",
            setup: "CREATE TABLE RnOld (a INT NOT NULL CONSTRAINT rn_pk PRIMARY KEY, b INT CONSTRAINT rn_uq UNIQUE,
                      c INT CONSTRAINT rn_ck CHECK (c > 0), d INT CONSTRAINT rn_df DEFAULT 4, e AS a * 2);
                    CREATE INDEX rn_ix ON RnOld (d) INCLUDE (b);
                    CREATE TABLE RnChild (x INT CONSTRAINT rn_fk REFERENCES RnOld (a));
                    INSERT RnOld (a, b, c) VALUES (1, 1, 1);
                    CREATE SEQUENCE RnSeq START WITH 7;",
            query: "EXEC sp_rename 'dbo.rn_pk', 'rn_pk2'; EXEC sp_rename 'dbo.rn_uq', 'rn_uq2'; EXEC sp_rename 'dbo.rn_ck', 'rn_ck2';
                    EXEC sp_rename 'dbo.rn_df', 'rn_df2', 'OBJECT'; EXEC sp_rename 'dbo.rn_fk', 'rn_fk2';
                    EXEC sp_rename 'dbo.RnOld.rn_ix', 'rn.ix2', 'INDEX';
                    EXEC sp_rename 'dbo.RnOld.b', 'b 2', 'COLUMN';
                    EXEC sp_rename 'dbo.RnOld', 'RnNew'; EXEC sp_rename 'dbo.RnSeq', 'RnSeq2';
                    SELECT name FROM sys.objects WHERE name LIKE 'rn[_]%' ORDER BY name;
                    SELECT i.name, c.name FROM sys.index_columns k JOIN sys.indexes i ON i.object_id = k.object_id AND i.index_id = k.index_id
                      JOIN sys.columns c ON c.object_id = k.object_id AND c.column_id = k.column_id
                      WHERE k.object_id = OBJECT_ID('dbo.RnNew') ORDER BY 1, 2;
                    EXEC ('INSERT RnNew (a, [b 2], c) VALUES (2, 2, 2); INSERT RnChild VALUES (2); SELECT * FROM RnNew ORDER BY a');
                    BEGIN TRY EXEC ('INSERT RnNew (a, c) VALUES (1, 1)') END TRY BEGIN CATCH SELECT ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC ('INSERT RnNew (a, [b 2], c) VALUES (3, 1, 1)') END TRY BEGIN CATCH SELECT ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC ('UPDATE RnNew SET c = 0') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('DELETE RnNew WHERE a = 2') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    EXEC ('SELECT NEXT VALUE FOR dbo.RnSeq2');
                    BEGIN TRY EXEC sp_rename 'dbo.RnNew.a', 'z', 'COLUMN' END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC sp_rename 'dbo.nope', 'z' END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_PROCEDURE() END CATCH;
                    BEGIN TRY EXEC sp_rename 'dbo.RnNew', 'RnChild' END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRAN; EXEC sp_rename 'dbo.RnNew', 'RnThird'; ROLLBACK;
                    SELECT name FROM sys.tables WHERE name IN ('RnNew', 'RnThird');",
            expected_rows: vec![
                vec!["rn_ck2"],
                vec!["rn_df2"],
                vec!["rn_fk2"],
                vec!["rn_pk2"],
                vec!["rn_uq2"],
                vec!["rn.ix2", "b 2"],
                vec!["rn.ix2", "d"],
                vec!["rn_pk2", "a"],
                vec!["rn_uq2", "b 2"],
                vec!["1", "1", "1", "4", "2"],
                vec!["2", "2", "2", "4", "4"],
                vec!["Violation of PRIMARY KEY constraint 'rn_pk2'. Cannot insert duplicate key in object 'dbo.RnNew'. The duplicate key value is (1)."],
                vec!["Violation of UNIQUE KEY constraint 'rn_uq2'. Cannot insert duplicate key in object 'dbo.RnNew'. The duplicate key value is (1)."],
                vec!["547"],
                vec!["547"],
                vec!["7"],
                vec!["15336"],
                vec!["15225", "sp_rename"],
                vec!["15335"],
                vec!["RnNew"],
            ],
        },
        Scenario {
            name: "computed_columns_accept_constraints",
            setup: "CREATE TABLE CcParent (a INT NOT NULL, b AS (a + 1) * 2 PERSISTED NOT NULL CONSTRAINT cc_pk PRIMARY KEY,
                      c AS a % 10 CONSTRAINT cc_uq UNIQUE NONCLUSTERED, d AS a * 3 PERSISTED CONSTRAINT cc_ck CHECK (d < 90));
                    INSERT CcParent (a) VALUES (1), (2);
                    CREATE TABLE CcChild (x INT, y AS x * 2 PERSISTED CONSTRAINT cc_fk REFERENCES CcParent (b));
                    ALTER TABLE CcChild ADD z AS x + 1 PERSISTED CONSTRAINT cc_ck2 CHECK (z > 0), w AS x + 2 CONSTRAINT cc_uq2 UNIQUE;",
            query: "INSERT CcChild (x) VALUES (2); SELECT * FROM CcParent ORDER BY a; SELECT * FROM CcChild;
                    BEGIN TRY INSERT CcParent (a) VALUES (1) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY INSERT CcParent (a) VALUES (12) END TRY BEGIN CATCH SELECT ERROR_MESSAGE() END CATCH;
                    BEGIN TRY INSERT CcParent (a) VALUES (30) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY INSERT CcChild (x) VALUES (4) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY INSERT CcChild (x) VALUES (2) END TRY BEGIN CATCH SELECT ERROR_MESSAGE() END CATCH;
                    BEGIN TRY DELETE CcParent WHERE a = 1 END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    SELECT name, is_primary_key, is_unique_constraint, type_desc FROM sys.indexes WHERE name LIKE 'cc[_]%' ORDER BY name;
                    CREATE TABLE #cc (a INT, b AS (a + 1) * 2 PERSISTED NOT NULL PRIMARY KEY, c AS a + 1 UNIQUE, d AS a PERSISTED CHECK (d > 0));
                    INSERT #cc (a) VALUES (1); SELECT * FROM #cc;
                    DECLARE @cc TABLE (a INT, b AS a * 2 UNIQUE); INSERT @cc (a) VALUES (1); SELECT * FROM @cc;
                    BEGIN TRY INSERT #cc (a) VALUES (1) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY INSERT #cc (a) VALUES (-1) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    ALTER TABLE CcChild DROP CONSTRAINT cc_fk; ALTER TABLE CcParent DROP CONSTRAINT cc_pk;
                    BEGIN TRY EXEC ('CREATE TABLE CcBad (a INT, b AS a * 2 CHECK (b > 0))') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;",
            expected_rows: vec![
                vec!["1", "4", "1", "3"],
                vec!["2", "6", "2", "6"],
                vec!["2", "4", "3", "4"],
                vec!["2627"],
                vec!["Violation of UNIQUE KEY constraint 'cc_uq'. Cannot insert duplicate key in object 'dbo.CcParent'. The duplicate key value is (2)."],
                vec!["547"],
                vec!["547"],
                vec!["Violation of UNIQUE KEY constraint 'cc_uq2'. Cannot insert duplicate key in object 'dbo.CcChild'. The duplicate key value is (4)."],
                vec!["547"],
                vec!["cc_pk", "1", "0", "CLUSTERED"],
                vec!["cc_uq", "0", "1", "NONCLUSTERED"],
                vec!["cc_uq2", "0", "1", "NONCLUSTERED"],
                vec!["1", "4", "2", "1"],
                vec!["1", "2"],
                vec!["2627"],
                vec!["547"],
                vec!["8183"],
            ],
        },
        Scenario {
            name: "bitwise_operators_bind_like_addition",
            setup: "CREATE TABLE BitOrder (a INT, b AS a | 1 & 6, CHECK (a | 1 & 6 >= 0)); INSERT BitOrder (a) VALUES (1), (6), (9);",
            query: "SELECT 1|2&4, 1^3&2, 1|2^3, 4|1+1, 5&6|1, 2*3&5, -7*2&3;
                    SELECT a, b, a^a&3 FROM BitOrder WHERE a|2&3 > 2 ORDER BY a;
                    SELECT 1.+2, 1.*3, .5, 10./4, CONVERT(VARCHAR(23), {d '2020-01-02'}, 121), CONVERT(VARCHAR(23), {ts '2020-01-02 03:04:05'}, 121), {fn UCASE('a')};",
            expected_rows: vec![
                vec!["0", "2", "0", "6", "5", "4", "2"],
                vec!["1", "0", "0"],
                vec!["9", "0", "0"],
                vec!["3", "3", "0.5", "2.500000", "2020-01-02 00:00:00.000", "2020-01-02 03:04:05.000", "A"],
            ],
        },
        Scenario {
            name: "stored_definitions_are_normalized",
            setup: "CREATE FUNCTION dbo.DefTen (@a INT) RETURNS INT AS BEGIN RETURN @a * 10 END;
                    GO
                    CREATE TABLE DefText (a INT DEFAULT 1 + 2 * 3 NOT NULL, b INT DEFAULT -1, c VARCHAR(20) DEFAULT 'it''s' + 'x', d DATETIME DEFAULT CURRENT_TIMESTAMP,
                      e AS (a + 1) * 2 - b, f AS CASE WHEN a > 1 AND b IN (1, 2) THEN -a ELSE a * 1e2 END, g AS YEAR(d), h AS IIF(a = 1, 'x', N'y'),
                      i AS CAST(a AS VARCHAR(10)) + c, j AS dbo.DefTen(a), k AS DATEDIFF(dd, d, GETDATE()), l AS NEWID(),
                      CONSTRAINT dt1 CHECK (a IN (1, 2, 7) OR b BETWEEN 1 AND 5 + 1), CONSTRAINT dt2 CHECK (NOT (c LIKE 'z%' AND a + 1 = 3) AND (a > 0 OR b > 0)));
                    CREATE INDEX dt_ix ON DefText (a) WHERE a > 1 AND c IS NOT NULL AND b IN (1, -1);",
            query: "SELECT name, definition FROM sys.computed_columns WHERE object_id = OBJECT_ID('DefText') ORDER BY column_id;
                    SELECT definition FROM sys.default_constraints WHERE parent_object_id = OBJECT_ID('DefText') ORDER BY parent_column_id;
                    SELECT definition FROM sys.check_constraints WHERE parent_object_id = OBJECT_ID('DefText') ORDER BY name;
                    SELECT filter_definition FROM sys.indexes WHERE name = 'dt_ix';
                    INSERT DefText (d) VALUES (GETDATE()), (GETDATE());
                    SELECT a, b, c, e, j, k FROM DefText; SELECT COUNT(DISTINCT l) FROM DefText;
                    BEGIN TRY EXEC ('CREATE INDEX dt_k ON DefText (k)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('ALTER TABLE DefText ADD m AS GETDATE() PERSISTED') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('DROP FUNCTION dbo.DefTen') END TRY BEGIN CATCH SELECT ERROR_MESSAGE() END CATCH;
                    BEGIN TRY EXEC ('ALTER FUNCTION dbo.DefTen (@a INT) RETURNS INT AS BEGIN RETURN @a END') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;",
            expected_rows: vec![
                vec!["e", "(([a]+(1))*(2)-[b])"],
                vec!["f", "(case when [a]>(1) AND ([b]=(2) OR [b]=(1)) then  -[a] else [a]*(1.0000000000000000e+002) end)"],
                vec!["g", "(datepart(year,[d]))"],
                vec!["h", "(case when [a]=(1) then 'x' else N'y' end)"],
                vec!["i", "(CONVERT([varchar](10),[a])+[c])"],
                vec!["j", "([dbo].[DefTen]([a]))"],
                vec!["k", "(datediff(day,[d],getdate()))"],
                vec!["l", "(newid())"],
                vec!["((1)+(2)*(3))"],
                vec!["((-1))"],
                vec!["('it''s'+'x')"],
                vec!["(getdate())"],
                vec!["([a]=(7) OR [a]=(2) OR [a]=(1) OR [b]>=(1) AND [b]<=((5)+(1)))"],
                vec!["(NOT ([c] like 'z%' AND ([a]+(1))=(3)) AND ([a]>(0) OR [b]>(0)))"],
                vec!["([a]>(1) AND [c] IS NOT NULL AND ([b] IN ((1), (-1))))"],
                vec!["7", "-1", "it'sx", "17", "70", "0"],
                vec!["7", "-1", "it'sx", "17", "70", "0"],
                vec!["2"],
                vec!["2729"],
                vec!["4936"],
                vec!["Cannot DROP FUNCTION 'dbo.DefTen' because it is being referenced by object 'DefText'."],
                vec!["3729"],
            ],
        },
        Scenario {
            name: "ignore_dup_key_skips_rows",
            setup: "CREATE TABLE SkipKey (id INT IDENTITY, a INT CONSTRAINT sk_p PRIMARY KEY WITH (IGNORE_DUP_KEY = ON), b VARCHAR(10) NULL);
                    CREATE UNIQUE INDEX sk_b ON SkipKey (b) WITH (IGNORE_DUP_KEY = ON);
                    CREATE TABLE SkipLog (a INT);",
            query: "INSERT SkipKey (a, b) VALUES (1, 'x'), (1, 'y'), (2, 'X'), (3, NULL), (4, NULL), (5, 'z'); SELECT @@ROWCOUNT, @@ERROR;
                    INSERT SkipKey (a, b) OUTPUT inserted.a INTO SkipLog SELECT 5, 'm' UNION ALL SELECT 6, 'n'; SELECT @@ROWCOUNT;
                    INSERT SkipKey (a, b) EXEC ('SELECT 6, ''q'' UNION ALL SELECT 7, ''r'''); SELECT @@ROWCOUNT;
                    SELECT id, a, b FROM SkipKey ORDER BY a; SELECT a FROM SkipLog; SELECT IDENT_CURRENT('SkipKey');
                    BEGIN TRY UPDATE SkipKey SET a = 1 WHERE a = 3 END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY MERGE SkipKey t USING (VALUES (1)) s(a) ON 1 = 0 WHEN NOT MATCHED THEN INSERT (a, b) VALUES (s.a, 'new'); END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY INSERT SkipKey (a, b) VALUES (1, 'x'); SELECT 'skipped' END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    SELECT name, ignore_dup_key FROM sys.indexes WHERE object_id = OBJECT_ID('SkipKey') ORDER BY name;
                    ALTER INDEX sk_b ON SkipKey SET (IGNORE_DUP_KEY = OFF);
                    BEGIN TRY INSERT SkipKey (a, b) VALUES (9, 'x') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('ALTER INDEX sk_p ON SkipKey SET (IGNORE_DUP_KEY = OFF)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('CREATE INDEX sk_n ON SkipKey (id) WITH (IGNORE_DUP_KEY = ON)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY EXEC ('CREATE UNIQUE INDEX sk_f ON SkipKey (id) WHERE id > 1 WITH (IGNORE_DUP_KEY = ON)') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    DECLARE @t TABLE (a INT PRIMARY KEY WITH (IGNORE_DUP_KEY = ON)); INSERT @t VALUES (1), (1), (2); SELECT a FROM @t ORDER BY a;",
            expected_rows: vec![
                vec!["3", "0"],
                vec!["1"],
                vec!["1"],
                vec!["1", "1", "x"],
                vec!["4", "3", "NULL"],
                vec!["6", "5", "z"],
                vec!["8", "6", "n"],
                vec!["10", "7", "r"],
                vec!["6"],
                vec!["10"],
                vec!["2627"],
                vec!["2627"],
                vec!["skipped"],
                vec!["sk_b", "1"],
                vec!["sk_p", "1"],
                vec!["2601"],
                vec!["1979"],
                vec!["1916"],
                vec!["10618"],
                vec!["1"],
                vec!["2"],
            ],
        },
        Scenario {
            name: "properties_and_row_counts_have_their_types",
            setup: "CREATE TABLE RowPart (a INT PRIMARY KEY, b VARCHAR(20)); CREATE INDEX rp_b ON RowPart (b) WHERE b > 'b'; INSERT RowPart VALUES (1, 'a'), (2, 'b'), (3, 'c'); DELETE RowPart WHERE a = 2;",
            query: "SELECT index_id, rows FROM sys.partitions WHERE object_id = OBJECT_ID('RowPart') ORDER BY index_id;
                    SELECT SUM(row_count) FROM sys.dm_db_partition_stats WHERE object_id = OBJECT_ID('RowPart') AND index_id < 2;
                    SELECT SQL_VARIANT_PROPERTY(SERVERPROPERTY('EngineEdition'), 'BaseType'), SQL_VARIANT_PROPERTY(SERVERPROPERTY('Edition'), 'BaseType'),
                      SQL_VARIANT_PROPERTY(SERVERPROPERTY('SqlCharSet'), 'BaseType'), SQL_VARIANT_PROPERTY(DATABASEPROPERTYEX(DB_NAME(), 'IsAutoCreateStatistics'), 'BaseType');
                    SELECT CAST(SERVERPROPERTY('EngineEdition') AS INT) + 1, DATABASEPROPERTYEX('no such database', 'Status'), DATABASEPROPERTYEX(DB_NAME(), 'LCID');
                    SELECT SQL_VARIANT_PROPERTY(STRING_AGG(b, ','), 'BaseType'), SQL_VARIANT_PROPERTY(STRING_AGG(a, ','), 'BaseType'), STRING_AGG(b, ',') WITHIN GROUP (ORDER BY a DESC) FROM RowPart;
                    BEGIN TRY SELECT LEN(STRING_AGG(REPLICATE(b, 5000), ',')) FROM RowPart END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;",
            expected_rows: vec![
                vec!["1", "2"],
                vec!["2", "1"],
                vec!["2"],
                vec!["int", "nvarchar", "tinyint", "int"],
                vec!["4", "NULL", "1033"],
                vec!["varchar", "nvarchar", "c,a"],
                vec!["9829"],
            ],
        },
        Scenario {
            name: "partitioned_tables_switch_split_and_merge",
            setup: "CREATE PARTITION FUNCTION PtF (INT) AS RANGE RIGHT FOR VALUES (10, 20); CREATE PARTITION SCHEME PtS AS PARTITION PtF ALL TO ([PRIMARY]); CREATE TABLE PtT (id INT NOT NULL, v VARCHAR(5), CONSTRAINT PtPk PRIMARY KEY (id)) ON PtS (id); CREATE TABLE PtO (id INT NOT NULL CONSTRAINT PtOk PRIMARY KEY, v VARCHAR(5)); INSERT PtT VALUES (1, 'a'), (10, 'b'), (15, 'c'), (20, 'd'), (NULLIF(25, 0), 'e');",
            query: "SELECT id, $PARTITION.PtF(id) FROM PtT ORDER BY id;
                    SELECT partition_number, rows FROM sys.partitions WHERE object_id = OBJECT_ID('PtT') ORDER BY 1;
                    ALTER TABLE PtT SWITCH PARTITION 2 TO PtO; SELECT id FROM PtO ORDER BY id; SELECT id FROM PtT ORDER BY id;
                    ALTER PARTITION SCHEME PtS NEXT USED [PRIMARY]; ALTER PARTITION FUNCTION PtF () SPLIT RANGE (22); SELECT id, $PARTITION.PtF(id) FROM PtT ORDER BY id;
                    ALTER PARTITION FUNCTION PtF () MERGE RANGE (10); SELECT partition_number, rows FROM sys.partitions WHERE object_id = OBJECT_ID('PtT') ORDER BY 1;
                    TRUNCATE TABLE PtT WITH (PARTITIONS (3)); SELECT id FROM PtT ORDER BY id;
                    BEGIN TRY EXEC ('ALTER TABLE PtT SWITCH PARTITION 9 TO PtO') END TRY BEGIN CATCH SELECT 1, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    BEGIN TRY EXEC ('DROP PARTITION SCHEME PtS') END TRY BEGIN CATCH SELECT 2, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    BEGIN TRY EXEC ('ALTER INDEX PtPk ON PtT REBUILD PARTITION = 8') END TRY BEGIN CATCH SELECT 3, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;",
            expected_rows: vec![
                vec!["1", "1"],
                vec!["10", "2"],
                vec!["15", "2"],
                vec!["20", "3"],
                vec!["25", "3"],
                vec!["1", "1"],
                vec!["2", "2"],
                vec!["3", "2"],
                vec!["10"],
                vec!["15"],
                vec!["1"],
                vec!["20"],
                vec!["25"],
                vec!["1", "1"],
                vec!["20", "3"],
                vec!["25", "4"],
                vec!["1", "1"],
                vec!["2", "1"],
                vec!["3", "1"],
                vec!["1"],
                vec!["20"],
                vec!["1", "4950 1 ALTER TABLE SWITCH statement failed because partition number 9 does not exist in table 'db.dbo.PtT'."],
                vec!["2", "7717 1 The partition scheme \"PtS\" is currently being used to partition one or more tables."],
                vec!["3", "7730 1 Alter index statement failed because partition number 8 does not exist in index 'PtPk'."],
            ],
        },
        Scenario {
            name: "partition_numbers_that_do_not_exist",
            setup: "CREATE PARTITION FUNCTION PnF (INT) AS RANGE LEFT FOR VALUES (1, 2); CREATE PARTITION SCHEME PnS AS PARTITION PnF ALL TO ([PRIMARY]); CREATE TABLE PnT (id INT NOT NULL CONSTRAINT PnK PRIMARY KEY, a INT) ON PnS (id); CREATE INDEX PnI ON PnT (a); CREATE TABLE PnH (id INT) ON PnS (id); CREATE TABLE PnM (id INT NOT NULL CONSTRAINT PnMK PRIMARY KEY, a INT) ON PnS (id); CREATE INDEX PnMI ON PnM (a) ON [PRIMARY];",
            query: "BEGIN TRY EXEC ('ALTER INDEX PnI ON PnT REBUILD PARTITION = 8') END TRY BEGIN CATCH SELECT 1, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER INDEX PnI ON PnT REORGANIZE PARTITION = 8') END TRY BEGIN CATCH SELECT 2, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER INDEX PnI ON PnT REBUILD PARTITION = 0') END TRY BEGIN CATCH SELECT 3, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER INDEX ALL ON PnT REBUILD PARTITION = 8') END TRY BEGIN CATCH SELECT 4, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER INDEX ALL ON PnT REORGANIZE PARTITION = 8') END TRY BEGIN CATCH SELECT 5, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER TABLE PnT REBUILD PARTITION = 8') END TRY BEGIN CATCH SELECT 6, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER TABLE PnH REBUILD PARTITION = 8') END TRY BEGIN CATCH SELECT 7, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER INDEX ALL ON PnH REBUILD PARTITION = 1') END TRY BEGIN CATCH SELECT 8, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER INDEX ALL ON PnH REORGANIZE PARTITION = 8') END TRY BEGIN CATCH SELECT 9, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER INDEX ALL ON PnM REBUILD PARTITION = 1') END TRY BEGIN CATCH SELECT 10, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('DROP INDEX PnT.PnI, PnI ON PnT') END TRY BEGIN CATCH SELECT 11, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;",
            expected_rows: vec![
                vec!["1", "7730 1 Alter index statement failed because partition number 8 does not exist in index 'PnI'."],
                vec!["2", "2586 1 Cannot find partition number 8 for index \"PnI\", table \"PnT\"."],
                vec!["3", "7722 1 Invalid partition number 0 specified for index 'PnI', partition number can range from 1 to 15000."],
                vec!["4", "7730 1 Alter index statement failed because partition number 8 does not exist in index 'PnK'."],
                vec!["5", "2586 1 Cannot find partition number 8 for index \"PnK\", table \"PnT\"."],
                vec!["6", "7730 1 Alter index statement failed because partition number 8 does not exist in index 'PnK'."],
                vec!["7", "7730 1 Alter table statement failed because partition number 8 does not exist in table 'PnH'."],
                vec!["8", "7732 1 Cannot specify partition number in Alter index statement along with keyword ALL to rebuild partitions of table 'PnH' when the table does not have any regular indexes."],
                vec!["9", "2585 1 Cannot find partition number 8 for table \"PnH\"."],
                vec!["10", "7733 2 'ALTER INDEX' statement failed. The index 'PnMK' is partitioned while index 'PnMI' is not partitioned."],
                vec!["11", "10602 1 Mixing old and new syntax in CREATE/ALTER/DROP INDEX statement is not allowed."],
            ],
        },
        Scenario {
            name: "column_and_module_permissions",
            setup: "CREATE TABLE PmT (id INT, secret INT, open_col INT); INSERT PmT VALUES (1, 2, 3); EXEC ('CREATE VIEW PmV AS SELECT id, secret FROM PmT'); EXEC ('CREATE PROCEDURE PmP AS SELECT secret FROM PmT'); EXEC ('CREATE FUNCTION PmF (@a INT) RETURNS INT AS BEGIN RETURN @a + 1 END'); CREATE USER PmU WITHOUT LOGIN; GRANT SELECT ON PmT (id, open_col) TO PmU; GRANT UPDATE ON PmT (open_col) TO PmU; GRANT EXECUTE ON PmP TO PmU;",
            query: "EXECUTE AS USER = 'PmU';
                    SELECT id, open_col FROM PmT; EXEC PmP;
                    BEGIN TRY EXEC ('SELECT secret FROM PmT') END TRY BEGIN CATCH SELECT 1, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    BEGIN TRY EXEC ('SELECT id FROM PmT WHERE secret = 2') END TRY BEGIN CATCH SELECT 2, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    BEGIN TRY EXEC ('SELECT * FROM PmT') END TRY BEGIN CATCH SELECT 3, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    BEGIN TRY EXEC ('SELECT id FROM PmV') END TRY BEGIN CATCH SELECT 4, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    BEGIN TRY EXEC ('SELECT dbo.PmF(1)') END TRY BEGIN CATCH SELECT 5, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    BEGIN TRY EXEC ('UPDATE PmT SET secret = 1') END TRY BEGIN CATCH SELECT 6, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    UPDATE PmT SET open_col = 9 WHERE id = 1;
                    BEGIN TRY EXEC ('DELETE PmT') END TRY BEGIN CATCH SELECT 7, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    BEGIN TRY EXEC ('INSERT PmT (id) SELECT id FROM PmV') END TRY BEGIN CATCH SELECT 8, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db')) END CATCH;
                    REVERT; SELECT open_col FROM PmT; SELECT permission_name, state_desc, minor_id FROM sys.database_permissions WHERE major_id = OBJECT_ID('PmT') ORDER BY 1, 3;",
            expected_rows: vec![
                vec!["1", "3"],
                vec!["2"],
                vec!["1", "230 1 The SELECT permission was denied on the column 'secret' of the object 'PmT', database 'db', schema 'dbo'."],
                vec!["2", "230 1 The SELECT permission was denied on the column 'secret' of the object 'PmT', database 'db', schema 'dbo'."],
                vec!["3", "230 1 The SELECT permission was denied on the column 'secret' of the object 'PmT', database 'db', schema 'dbo'."],
                vec!["4", "229 5 The SELECT permission was denied on the object 'PmV', database 'db', schema 'dbo'."],
                vec!["5", "229 5 The EXECUTE permission was denied on the object 'PmF', database 'db', schema 'dbo'."],
                vec!["6", "230 1 The UPDATE permission was denied on the column 'secret' of the object 'PmT', database 'db', schema 'dbo'."],
                vec!["7", "229 5 The DELETE permission was denied on the object 'PmT', database 'db', schema 'dbo'."],
                vec!["8", "229 5 The SELECT permission was denied on the object 'PmV', database 'db', schema 'dbo'."],
                vec!["9"],
                vec!["SELECT", "GRANT", "1"],
                vec!["SELECT", "GRANT", "3"],
                vec!["UPDATE", "GRANT", "3"],
            ],
        },
        Scenario {
            name: "schema_binding_keeps_what_a_module_reads",
            setup: "CREATE TABLE SbT (id INT NOT NULL, a INT, b INT); EXEC ('CREATE VIEW dbo.SbV WITH SCHEMABINDING AS SELECT id, a FROM dbo.SbT'); EXEC ('CREATE VIEW dbo.SbO AS SELECT id FROM dbo.SbT');",
            query: "BEGIN TRY EXEC ('DROP TABLE SbT') END TRY BEGIN CATCH SELECT 1, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER TABLE SbT DROP COLUMN a') END TRY BEGIN CATCH SELECT 2, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('ALTER TABLE SbT ALTER COLUMN a BIGINT') END TRY BEGIN CATCH SELECT 3, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    ALTER TABLE SbT DROP COLUMN b; ALTER TABLE SbT ADD c INT;
                    BEGIN TRY EXEC ('CREATE VIEW dbo.SbX WITH SCHEMABINDING AS SELECT id FROM SbT') END TRY BEGIN CATCH SELECT 4, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE VIEW dbo.SbX WITH SCHEMABINDING AS SELECT * FROM dbo.SbT') END TRY BEGIN CATCH SELECT 5, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE VIEW dbo.SbX WITH SCHEMABINDING AS SELECT id FROM dbo.SbO') END TRY BEGIN CATCH SELECT 6, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE VIEW dbo.SbX AS SELECT id FROM #t') END TRY BEGIN CATCH SELECT 7, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    SELECT OBJECTPROPERTY(OBJECT_ID('SbV'), 'IsSchemaBound'), OBJECTPROPERTY(OBJECT_ID('SbO'), 'IsSchemaBound'); DROP VIEW SbV; DROP TABLE SbT; SELECT OBJECT_ID('SbT');",
            expected_rows: vec![
                vec!["1", "3729 1 Cannot DROP TABLE 'SbT' because it is being referenced by object 'SbV'."],
                vec!["2", "4922 9 ALTER TABLE DROP COLUMN a failed because one or more objects access this column."],
                vec!["3", "4922 9 ALTER TABLE ALTER COLUMN a failed because one or more objects access this column."],
                vec!["4", "4512 3 Cannot schema bind view 'dbo.SbX' because name 'SbT' is invalid for schema binding. Names must be in two-part format and an object cannot reference itself."],
                vec!["5", "1054 6 Syntax '*' is not allowed in schema-bound objects."],
                vec!["6", "4513 2 Cannot schema bind view 'dbo.SbX'. 'dbo.SbO' is not schema bound."],
                vec!["7", "4508 1 Views or functions are not allowed on temporary tables. Table names that begin with '#' denote temporary tables."],
                vec!["1", "0"],
                vec!["NULL"],
            ],
        },
        Scenario {
            name: "indexed_view_keys_stay_unique",
            setup: "CREATE TABLE IvT (id INT NOT NULL PRIMARY KEY, g INT NOT NULL, q INT NOT NULL); INSERT IvT VALUES (1, 1, 5), (2, 1, 6), (3, 2, 7); EXEC ('CREATE VIEW dbo.IvS WITH SCHEMABINDING AS SELECT g, SUM(q) AS s, COUNT_BIG(*) AS n FROM dbo.IvT GROUP BY g'); EXEC ('CREATE VIEW dbo.IvQ WITH SCHEMABINDING AS SELECT id, q FROM dbo.IvT WHERE g = 2'); EXEC ('CREATE VIEW dbo.IvU AS SELECT id FROM dbo.IvT'); CREATE UNIQUE CLUSTERED INDEX IvC ON IvS (g); CREATE UNIQUE CLUSTERED INDEX IvD ON IvQ (q);",
            query: "INSERT IvT VALUES (4, 1, 7); SELECT * FROM IvS WITH (NOEXPAND) ORDER BY g;
                    BEGIN TRY EXEC ('INSERT IvT VALUES (5, 2, 7)') END TRY BEGIN CATCH SELECT 1, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('UPDATE IvT SET g = 2 WHERE id = 4') END TRY BEGIN CATCH SELECT 2, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE UNIQUE CLUSTERED INDEX x ON IvU (id)') END TRY BEGIN CATCH SELECT 3, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE INDEX IvN ON IvQ (id) INCLUDE (zz)') END TRY BEGIN CATCH SELECT 4, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE()) END CATCH;
                    CREATE INDEX IvN ON IvQ (id); SELECT name, index_id, type_desc FROM sys.indexes WHERE object_id = OBJECT_ID('IvQ') ORDER BY 2;
                    DROP INDEX IvD ON IvQ; SELECT COUNT(*) FROM sys.indexes WHERE object_id = OBJECT_ID('IvQ'); INSERT IvT VALUES (5, 2, 7); SELECT id FROM IvQ ORDER BY id;",
            expected_rows: vec![
                vec!["1", "18", "3"],
                vec!["2", "7", "1"],
                vec!["1", "2601 1 Cannot insert duplicate key row in object 'dbo.IvQ' with unique index 'IvD'. The duplicate key value is (7)."],
                vec!["2", "2601 1 Cannot insert duplicate key row in object 'dbo.IvQ' with unique index 'IvD'. The duplicate key value is (7)."],
                vec!["3", "1939 1 Cannot create index on view 'IvU' because the view is not schema bound."],
                vec!["4", "1911 1"],
                vec!["IvD", "1", "CLUSTERED"],
                vec!["IvN", "2", "NONCLUSTERED"],
                vec!["0"],
                vec!["3"],
                vec!["5"],
            ],
        },
        Scenario {
            name: "columnstore_and_xml_indexes",
            setup: "CREATE TABLE CsT (id INT NOT NULL CONSTRAINT CsPk PRIMARY KEY NONCLUSTERED, a INT, c AS a + 1); INSERT CsT VALUES (1, 5), (2, 6); CREATE CLUSTERED COLUMNSTORE INDEX CsC ON CsT; CREATE TABLE CsX (id INT NOT NULL CONSTRAINT CsXp PRIMARY KEY, d XML, a INT); CREATE NONCLUSTERED COLUMNSTORE INDEX CsN ON CsX (a, id) WHERE a > 1; CREATE PRIMARY XML INDEX XmP ON CsX (d); CREATE XML INDEX XmV ON CsX (d) USING XML INDEX XmP FOR VALUE; INSERT CsX VALUES (1, '<a>4</a>', 2);",
            query: "SELECT OBJECT_NAME(object_id), name, index_id, type_desc FROM sys.indexes WHERE object_id IN (OBJECT_ID('CsT'), OBJECT_ID('CsX')) ORDER BY 1, 3;
                    ALTER TABLE CsT ADD e INT; SELECT index_id, index_column_id, column_id, key_ordinal, is_included_column FROM sys.index_columns WHERE object_id = OBJECT_ID('CsT') ORDER BY 1, 2;
                    SELECT name, using_xml_index_id, secondary_type_desc FROM sys.xml_indexes WHERE object_id = OBJECT_ID('CsX') ORDER BY index_id;
                    UPDATE CsT SET a = 7 WHERE id = 2; SELECT id, a, c FROM CsT ORDER BY id; SELECT d.value('(/a)[1]', 'INT') FROM CsX;
                    BEGIN TRY EXEC ('CREATE COLUMNSTORE INDEX x ON CsT (a)') END TRY BEGIN CATCH SELECT 1, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE CLUSTERED COLUMNSTORE INDEX x ON CsX') END TRY BEGIN CATCH SELECT 2, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE UNIQUE COLUMNSTORE INDEX x ON CsX (a)') END TRY BEGIN CATCH SELECT 3, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE PRIMARY XML INDEX x ON CsX (a)') END TRY BEGIN CATCH SELECT 4, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE XML INDEX x ON CsX (d) USING XML INDEX nope FOR PATH') END TRY BEGIN CATCH SELECT 5, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE TRIGGER CsG ON CsT AFTER INSERT AS SELECT 1') END TRY BEGIN CATCH SELECT 6, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    DROP INDEX XmP ON CsX; SELECT name FROM sys.indexes WHERE object_id = OBJECT_ID('CsX') ORDER BY index_id;",
            expected_rows: vec![
                vec!["CsT", "CsC", "1", "CLUSTERED COLUMNSTORE"],
                vec!["CsT", "CsPk", "2", "NONCLUSTERED"],
                vec!["CsX", "CsXp", "1", "CLUSTERED"],
                vec!["CsX", "CsN", "2", "NONCLUSTERED COLUMNSTORE"],
                vec!["CsX", "XmP", "256000", "XML"],
                vec!["CsX", "XmV", "256001", "XML"],
                vec!["1", "1", "1", "0", "1"],
                vec!["1", "2", "2", "0", "1"],
                vec!["1", "3", "4", "0", "1"],
                vec!["2", "1", "1", "1", "0"],
                vec!["XmP", "NULL", "NULL"],
                vec!["XmV", "256000", "VALUE"],
                vec!["1", "5", "6"],
                vec!["2", "7", "8"],
                vec!["4"],
                vec!["1", "35339 1 Multiple columnstore indexes are not supported."],
                vec!["2", "35343 1 The statement failed. Column 'd' has a data type that cannot participate in a columnstore index."],
                vec!["3", "35301 1 The statement failed because a columnstore index cannot be unique. Create the columnstore index without the UNIQUE keyword or create a unique index without the COLUMNSTORE keyword."],
                vec!["4", "6330 201 Column 'a' on table 'CsX' is not of type XML, which is required to create an XML index on it."],
                vec!["5", "6333 202 Could not find PRIMARY XML index named 'nope' on table 'CsX'"],
                vec!["6", "35358 1 CREATE TRIGGER on table 'CsT' failed because you cannot create a trigger on a table with a clustered columnstore index. Consider enforcing the logic of the trigger in some other way, or if you must use a trigger, use a heap or B-tree index instead."],
                vec!["CsXp"],
                vec!["CsN"],
            ],
        },
        Scenario {
            name: "drop_existing_makes_the_index_of_a_constraint_clustered",
            setup: "CREATE TABLE DcP (id INT NOT NULL CONSTRAINT DcK PRIMARY KEY NONCLUSTERED, a INT NOT NULL CONSTRAINT DcU UNIQUE); CREATE TABLE DcC (id INT CONSTRAINT DcF REFERENCES DcP (id)); INSERT DcP VALUES (2, 1), (1, 2); INSERT DcC VALUES (1);",
            query: "BEGIN TRY EXEC ('CREATE UNIQUE CLUSTERED INDEX DcK ON DcP (id) WITH (DROP_EXISTING = ON)') END TRY BEGIN CATCH SELECT 0, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    ALTER TABLE DcC DROP CONSTRAINT DcF; CREATE UNIQUE CLUSTERED INDEX DcK ON DcP (id) WITH (DROP_EXISTING = ON);
                    SELECT i.name, i.index_id, i.type_desc, CAST(i.is_primary_key AS INT), c.column_id FROM sys.indexes i JOIN sys.index_columns c ON c.object_id = i.object_id AND c.index_id = i.index_id WHERE i.object_id = OBJECT_ID('DcP') AND i.name = 'DcK';
                    ALTER TABLE DcC ADD CONSTRAINT DcF FOREIGN KEY (id) REFERENCES DcP (id); SELECT f.key_index_id, k.unique_index_id FROM sys.foreign_keys f JOIN sys.key_constraints k ON k.name = 'DcK' WHERE f.name = 'DcF';
                    BEGIN TRY EXEC ('CREATE UNIQUE CLUSTERED INDEX DcU ON DcP (a) WITH (DROP_EXISTING = ON)') END TRY BEGIN CATCH SELECT 1, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE UNIQUE INDEX DcK ON DcP (id) WITH (DROP_EXISTING = ON)') END TRY BEGIN CATCH SELECT 2, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE UNIQUE INDEX DcK ON DcP (a) WITH (DROP_EXISTING = ON)') END TRY BEGIN CATCH SELECT 3, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE UNIQUE INDEX DcU ON DcP (a) INCLUDE (id) WITH (DROP_EXISTING = ON)') END TRY BEGIN CATCH SELECT 4, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE()) END CATCH;
                    BEGIN TRY EXEC ('INSERT DcP VALUES (1, 3)') END TRY BEGIN CATCH SELECT 5, ERROR_NUMBER() END CATCH;",
            expected_rows: vec![
                vec!["0", "1930 1 Cannot convert a nonclustered index to a clustered index because a foreign key constraint references the index. Remove the foreign key constraint and then retry the operation."],
                vec!["DcK", "1", "CLUSTERED", "1", "1"],
                vec!["1", "1"],
                vec!["1", "1902 3 Cannot create more than one clustered index on table 'DcP'. Drop the existing clustered index 'DcK' before creating another."],
                vec!["2", "1925 2"],
                vec!["3", "1907 2"],
                vec!["4", "1907 1"],
                vec!["5", "2627"],
            ],
        },
        Scenario {
            name: "drop_existing_replaces_an_index",
            setup: "CREATE TABLE DeT (id INT NOT NULL CONSTRAINT DePk PRIMARY KEY, a INT, b INT); INSERT DeT VALUES (1, 1, 1), (2, 1, 2); CREATE INDEX DeI ON DeT (a); CREATE INDEX DeJ ON DeT (b);",
            query: "CREATE INDEX DeI ON DeT (b, a) WITH (DROP_EXISTING = ON); CREATE UNIQUE CLUSTERED INDEX DePk ON DeT (id) WITH (DROP_EXISTING = ON); SELECT i.name, i.index_id, c.column_id, c.key_ordinal FROM sys.indexes i JOIN sys.index_columns c ON c.object_id = i.object_id AND c.index_id = i.index_id WHERE i.object_id = OBJECT_ID('DeT') ORDER BY 2, 4;
                    BEGIN TRY EXEC ('CREATE INDEX nope ON DeT (a) WITH (DROP_EXISTING = ON)') END TRY BEGIN CATCH SELECT 1, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE UNIQUE INDEX DeI ON DeT (a) WITH (DROP_EXISTING = ON)') END TRY BEGIN CATCH SELECT 2, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE INDEX DePk ON DeT (id) WITH (DROP_EXISTING = ON)') END TRY BEGIN CATCH SELECT 3, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    BEGIN TRY EXEC ('CREATE UNIQUE CLUSTERED INDEX DePk ON DeT (a) WITH (DROP_EXISTING = ON)') END TRY BEGIN CATCH SELECT 4, CONCAT(ERROR_NUMBER(), ' ', ERROR_STATE(), ' ', ERROR_MESSAGE()) END CATCH;
                    INSERT DeT VALUES (3, 1, 1); DROP INDEX DeI ON DeT, DeJ ON DeT; SELECT name FROM sys.indexes WHERE object_id = OBJECT_ID('DeT');",
            expected_rows: vec![
                vec!["DePk", "1", "1", "1"],
                vec!["DeI", "2", "3", "1"],
                vec!["DeI", "2", "2", "2"],
                vec!["DeJ", "3", "3", "1"],
                vec!["1", "7999 9 Could not find any index named 'nope' for table 'DeT'."],
                vec!["2", "1505 1 The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for the object name 'dbo.DeT' and the index name 'DeI'. The duplicate key value is (1)."],
                vec!["3", "1907 1 Cannot recreate index 'DePk'. The new index definition does not match the constraint being enforced by the existing index."],
                vec!["4", "1907 2 Cannot recreate index 'DePk'. The new index definition does not match the constraint being enforced by the existing index."],
                vec!["DePk"],
            ],
        },
    ]
}
