pub mod broker_agent;
pub mod engine;
pub mod merge;
pub mod rpc;
pub mod security;
pub mod session;
pub mod sys_procs;

pub use engine::{CompiledSelectPlan, Engine, EngineMetrics};
pub use rpc::{CompiledRowSink, FastCellRef, FastRpcVal, RpcCall, RpcParam};
pub use session::Session;

#[cfg(test)]
mod tests {
    use super::*;
    use pockettsql_catalog::Instance;
    use pockettsql_types::{ExecOutput, SqlDecimal, SqlValue};

    #[test]
    fn engine_e2e_ddl_crud_output_decimal_guid_ci_tx_sp() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let outputs = sess
            .execute_batch(
                r#"
                CREATE DATABASE TestApp
                GO
                USE TestApp
                CREATE TABLE Users (
                    Id INT IDENTITY(1,1) PRIMARY KEY,
                    ExternalId UNIQUEIDENTIFIER NOT NULL,
                    Name NVARCHAR(100) NOT NULL,
                    Balance DECIMAL(18,2) NOT NULL,
                    Active BIT NOT NULL
                )
                INSERT INTO Users (ExternalId, Name, Balance, Active)
                OUTPUT INSERTED.Id, INSERTED.Name
                VALUES (NEWID(), N'ilyas', 123.45, 1)
                "#,
            )
            .unwrap();

        let rs = outputs
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .next()
            .unwrap();
        assert_eq!(rs.rows.len(), 1);
        assert_eq!(rs.rows[0][0], SqlValue::Int(1));
        assert_eq!(rs.rows[0][1], SqlValue::String("ilyas".into()));

        // CI_AS + trailing space + TOP + OFFSET/FETCH
        let sel = sess
            .execute_batch(
                "SELECT TOP 10 Id, ExternalId, Name, Balance, Active FROM Users WHERE Name = N'ILYAS   ' ORDER BY Id OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY",
            )
            .unwrap();
        let ExecOutput::ResultSet(rs) = &sel[0] else {
            panic!("expected rs");
        };
        assert_eq!(rs.rows.len(), 1);
        assert_eq!(
            rs.rows[0][3],
            SqlValue::Decimal(SqlDecimal::parse("123.45").unwrap())
        );
        assert_eq!(rs.rows[0][4], SqlValue::Bit(true));
        assert!(matches!(rs.rows[0][1], SqlValue::Guid(_)));

        // Procedural WHILE + IF + sp_executesql
        let proc_out = sess
            .execute_batch(
                r#"
                DECLARE @x INT = 1
                WHILE @x <= 3
                BEGIN
                    SET @x = @x + 1
                END
                SELECT @x AS FinalX
                EXEC sp_executesql N'SELECT Name, Balance FROM Users WHERE Balance > @minBal', N'@minBal DECIMAL(18,2)', @minBal = 100.00
                "#,
            )
            .unwrap();
        let sets: Vec<_> = proc_out
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[0].rows[0][0], SqlValue::Int(4));
        assert_eq!(sets[1].rows.len(), 1);

        // Transaction rollback
        let tx_out = sess
            .execute_batch(
                r#"
                BEGIN TRAN
                DELETE FROM Users
                ROLLBACK TRAN
                SELECT COUNT(*) AS StillThere FROM Users
                "#,
            )
            .unwrap();
        let ExecOutput::ResultSet(cnt_rs) = tx_out
            .iter()
            .find(|o| matches!(o, ExecOutput::ResultSet(_)))
            .unwrap()
        else {
            unreachable!();
        };
        assert_eq!(cnt_rs.rows[0][0], SqlValue::Int(1));

        // Catalog views
        let cat_out = sess
            .execute_batch(
                "SELECT name FROM sys.tables; SELECT TABLE_SCHEMA, TABLE_NAME FROM INFORMATION_SCHEMA.TABLES;",
            )
            .unwrap();
        let cat_sets: Vec<_> = cat_out
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(cat_sets[0].rows[0][0], SqlValue::String("Users".into()));
        assert_eq!(cat_sets[1].rows[0][0], SqlValue::String("dbo".into()));
        assert_eq!(cat_sets[1].rows[0][1], SqlValue::String("Users".into()));
    }

    #[test]
    fn engine_try_catch_and_describe_and_applock() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                CREATE TABLE Items (Id INT PRIMARY KEY, Val INT NOT NULL)
                INSERT INTO Items (Id, Val) VALUES (1, 10)
                BEGIN TRY
                    INSERT INTO Items (Id, Val) VALUES (1, 20)
                END TRY
                BEGIN CATCH
                    SELECT ERROR_NUMBER() AS ErrNum
                END CATCH
                "#,
            )
            .unwrap();
        let rs = out
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .next()
            .unwrap();
        assert_eq!(rs.rows[0][0], SqlValue::Int(2627));

        let desc = sess
            .execute_batch(
                r#"
                EXEC sp_describe_undeclared_parameters N'SELECT Id, Val FROM Items WHERE Val > @minVal'
                EXEC sp_describe_first_result_set N'SELECT Id, Val FROM Items WHERE Val > @minVal'
                DECLARE @rc INT
                EXEC @rc = sp_getapplock @Resource = N'my_lock', @LockMode = N'Exclusive', @LockOwner = N'Session', @LockTimeout = 0
                SELECT @rc AS LockRc
                EXEC sp_releaseapplock @Resource = N'my_lock', @LockOwner = N'Session'
                "#,
            )
            .unwrap();
        let sets: Vec<_> = desc
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(sets.len(), 3);
        assert_eq!(sets[0].rows[0][1], SqlValue::String("@minVal".into()));
        assert_eq!(sets[1].rows.len(), 2);
        assert_eq!(sets[2].rows[0][0], SqlValue::Int(0));
    }

    #[test]
    fn engine_v02_temp_tables_vars_views_procs_rowversion() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        // ROWVERSION auto-increment on INSERT & UPDATE + catalogs
        let rv_out = sess
            .execute_batch(
                r#"
                CREATE TABLE Depts (Id INT PRIMARY KEY, Name NVARCHAR(50) NOT NULL)
                CREATE TABLE Emps (
                    Id INT IDENTITY(1,1) PRIMARY KEY,
                    DeptId INT NOT NULL REFERENCES Depts(Id),
                    Name NVARCHAR(100) NOT NULL,
                    Rv ROWVERSION NOT NULL
                )
                INSERT INTO Depts (Id, Name) VALUES (10, N'Eng')
                INSERT INTO Emps (DeptId, Name) VALUES (10, N'Alice')
                SELECT Rv FROM Emps WHERE Id = 1
                UPDATE Emps SET Name = N'Alice2' WHERE Id = 1
                SELECT Rv FROM Emps WHERE Id = 1
                "#,
            )
            .unwrap();
        let rv_sets: Vec<_> = rv_out
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(rv_sets.len(), 2);
        let SqlValue::Binary(rv1) = &rv_sets[0].rows[0][0] else {
            panic!("expected binary rowversion");
        };
        let SqlValue::Binary(rv2) = &rv_sets[1].rows[0][0] else {
            panic!("expected binary rowversion after update");
        };
        assert_eq!(rv1.len(), 8);
        assert_eq!(rv2.len(), 8);
        assert!(rv2 > rv1, "rowversion must increase on update");

        // Temp table #tmp + SELECT INTO #snap + @t TABLE
        let tmp_out = sess
            .execute_batch(
                r#"
                CREATE TABLE #tmp (Id INT PRIMARY KEY, Note NVARCHAR(50))
                INSERT INTO #tmp (Id, Note) VALUES (1, N'one')
                SELECT Id, Name INTO #snap FROM Emps
                DECLARE @tv TABLE (K INT, V NVARCHAR(20))
                INSERT INTO @tv (K, V) VALUES (42, N'answer')
                SELECT t.Note, s.Name, tv.V FROM #tmp t CROSS JOIN #snap s CROSS JOIN @tv tv
                "#,
            )
            .unwrap();
        let tmp_rs = tmp_out
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .next()
            .unwrap();
        assert_eq!(tmp_rs.rows[0][0], SqlValue::String("one".into()));
        assert_eq!(tmp_rs.rows[0][1], SqlValue::String("Alice2".into()));
        assert_eq!(tmp_rs.rows[0][2], SqlValue::String("answer".into()));

        // #snap persists across batches, @tv is gone
        let snap_again = sess.execute_batch("SELECT Name FROM #snap").unwrap();
        let ExecOutput::ResultSet(rs_snap) = &snap_again[0] else {
            panic!("expected #snap result");
        };
        assert_eq!(rs_snap.rows[0][0], SqlValue::String("Alice2".into()));
        assert!(sess.execute_batch("SELECT * FROM @tv").is_err());

        // CREATE OR ALTER VIEW & PROCEDURE with OUTPUT + RETURN + catalogs
        let mod_out = sess
            .execute_batch(
                r#"
                CREATE VIEW dbo.v_Emps AS SELECT e.Id, e.Name, d.Name AS DeptName FROM Emps e JOIN Depts d ON d.Id = e.DeptId
                GO
                CREATE OR ALTER VIEW dbo.v_Emps AS SELECT e.Id, e.Name, d.Name AS DeptName FROM Emps e JOIN Depts d ON d.Id = e.DeptId WHERE e.Id > 0
                GO
                CREATE OR ALTER PROCEDURE dbo.sp_AddEmp
                    @DeptId INT,
                    @EmpName NVARCHAR(100) = N'DefaultBob',
                    @NewId INT OUTPUT
                AS
                BEGIN
                    INSERT INTO Emps (DeptId, Name) VALUES (@DeptId, @EmpName)
                    SET @NewId = SCOPE_IDENTITY()
                    RETURN 77
                END
                GO
                DECLARE @outId INT = 0
                DECLARE @rc INT = 0
                EXEC @rc = dbo.sp_AddEmp @DeptId = 10, @NewId = @outId OUTPUT
                SELECT @rc AS Rc, @outId AS CreatedId
                SELECT DeptName, COUNT(*) AS Cnt FROM dbo.v_Emps GROUP BY DeptName
                SELECT name FROM sys.procedures
                SELECT name FROM sys.views
                SELECT CONSTRAINT_TYPE FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS WHERE TABLE_NAME = N'Emps'
                SELECT ROUTINE_NAME, ROUTINE_TYPE FROM INFORMATION_SCHEMA.ROUTINES
                SELECT COUNT(*) FROM sys.index_columns
                SELECT COUNT(*) FROM sys.foreign_key_columns
                "#,
            )
            .unwrap();
        let mod_sets: Vec<_> = mod_out
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(mod_sets[0].rows[0][0], SqlValue::Int(77));
        assert_eq!(mod_sets[0].rows[0][1], SqlValue::Int(2));
        assert_eq!(mod_sets[1].rows[0][0], SqlValue::String("Eng".into()));
        assert_eq!(mod_sets[1].rows[0][1], SqlValue::Int(2));
        assert_eq!(mod_sets[2].rows[0][0], SqlValue::String("sp_AddEmp".into()));
        assert_eq!(mod_sets[3].rows[0][0], SqlValue::String("v_Emps".into()));
        assert!(!mod_sets[4].rows.is_empty());
        assert_eq!(mod_sets[5].rows.len(), 1);
        assert!(mod_sets[6].rows[0][0].as_i64().unwrap().unwrap() >= 2);
        assert_eq!(mod_sets[7].rows[0][0].as_i64().unwrap().unwrap(), 1);

        // DROP VIEW & PROCEDURE
        sess.execute_batch("DROP VIEW dbo.v_Emps; DROP PROCEDURE dbo.sp_AddEmp;")
            .unwrap();
    }

    #[test]
    fn engine_v02_merge_apply_json_string_multidml() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                CREATE TABLE Inventory (Id INT PRIMARY KEY, Name NVARCHAR(50) NOT NULL, Qty INT NOT NULL)
                INSERT INTO Inventory (Id, Name, Qty) VALUES (1, N'Widget', 10), (2, N'OldItem', 5)

                MERGE INTO Inventory AS t
                USING (VALUES (1, N'WidgetPro', 25), (3, N'Gadget', 7)) AS s(Id, Name, Qty)
                ON t.Id = s.Id
                WHEN MATCHED THEN
                    UPDATE SET t.Name = s.Name, t.Qty = s.Qty
                WHEN NOT MATCHED THEN
                    INSERT (Id, Name, Qty) VALUES (s.Id, s.Name, s.Qty)
                WHEN NOT MATCHED BY SOURCE THEN
                    DELETE
                OUTPUT $action AS Act, INSERTED.Id AS InsId, DELETED.Id AS DelId;

                SELECT STRING_AGG(Name, N'|') WITHIN GROUP (ORDER BY Id DESC) AS AggNames FROM Inventory

                SELECT s.value AS Tag
                FROM (SELECT N'a,b,c' AS Tags) x
                CROSS APPLY STRING_SPLIT(x.Tags, N',') s

                SELECT j.Name, j.Qty
                FROM (SELECT N'[{"name":"alpha","qty":3},{"name":"beta","qty":9}]' AS Doc) x
                CROSS APPLY OPENJSON(x.Doc) WITH (
                    Name NVARCHAR(50) N'$.name',
                    Qty INT N'$.qty'
                ) j
                ORDER BY j.Qty

                SELECT
                    JSON_VALUE(N'{"a":{"b":42}}', N'$.a.b') AS JVal,
                    ISJSON(N'{"ok":true}') AS IsOk,
                    JSON_QUERY(N'{"arr":[1,2]}', N'$.arr') AS JArr

                CREATE TABLE Adj (Id INT PRIMARY KEY, Delta INT NOT NULL)
                INSERT INTO Adj (Id, Delta) VALUES (1, 100)
                UPDATE i SET Qty = i.Qty + a.Delta FROM Inventory i JOIN Adj a ON a.Id = i.Id
                SELECT Qty FROM Inventory WHERE Id = 1

                DELETE i FROM Inventory i JOIN Adj a ON a.Id = i.Id
                SELECT COUNT(*) FROM Inventory
                "#,
            )
            .unwrap();

        let sets: Vec<_> = out
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .collect();
        // MERGE OUTPUT: 3 actions (UPDATE 1, INSERT 3, DELETE 2)
        assert_eq!(sets[0].rows.len(), 3);
        let acts: Vec<String> = sets[0]
            .rows
            .iter()
            .map(|r| r[0].to_display_string())
            .collect();
        assert!(acts.contains(&"UPDATE".to_string()));
        assert!(acts.contains(&"INSERT".to_string()));
        assert!(acts.contains(&"DELETE".to_string()));

        // STRING_AGG DESC (Id 3='Gadget', Id 1='WidgetPro')
        assert_eq!(sets[1].rows[0][0], SqlValue::String("Gadget|WidgetPro".into()));

        // STRING_SPLIT
        assert_eq!(sets[2].rows.len(), 3);
        assert_eq!(sets[2].rows[0][0], SqlValue::String("a".into()));
        assert_eq!(sets[2].rows[2][0], SqlValue::String("c".into()));

        // OPENJSON WITH
        assert_eq!(sets[3].rows.len(), 2);
        assert_eq!(sets[3].rows[0][0], SqlValue::String("alpha".into()));
        assert_eq!(sets[3].rows[0][1], SqlValue::Int(3));
        assert_eq!(sets[3].rows[1][0], SqlValue::String("beta".into()));
        assert_eq!(sets[3].rows[1][1], SqlValue::Int(9));

        // JSON_*
        assert_eq!(sets[4].rows[0][0], SqlValue::String("42".into()));
        assert_eq!(sets[4].rows[0][1], SqlValue::Int(1));
        assert_eq!(sets[4].rows[0][2], SqlValue::String("[1,2]".into()));

        // Multi-table UPDATE & DELETE
        assert_eq!(sets[5].rows[0][0], SqlValue::Int(125));
        assert_eq!(sets[6].rows[0][0], SqlValue::Int(1));
    }

    #[test]
    fn engine_v02_prepared_rpcs() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE TABLE PTest (Id INT PRIMARY KEY, V NVARCHAR(20))")
            .unwrap();
        sess.execute_batch("INSERT INTO PTest (Id, V) VALUES (1, N'one'), (2, N'two')")
            .unwrap();

        // sp_prepare (11)
        let prep_out = sess
            .execute_rpc(RpcCall {
                proc_name: "sp_prepare".into(),
                proc_id: Some(11),
                params: vec![
                    RpcParam::simple(
                        Some("@handle".into()),
                        SqlValue::Null,
                        pockettsql_types::SqlType::Int,
                        true,
                    ),
                    RpcParam::simple(
                        Some("@params".into()),
                        SqlValue::String("@id INT".into()),
                        pockettsql_types::SqlType::NVarChar(None),
                        false,
                    ),
                    RpcParam::simple(
                        Some("@stmt".into()),
                        SqlValue::String("SELECT V FROM PTest WHERE Id = @id".into()),
                        pockettsql_types::SqlType::NVarChar(None),
                        false,
                    ),
                ],
            })
            .unwrap();
        let handle = match &prep_out[0] {
            ExecOutput::ReturnValue { value, .. } => value.as_i64().unwrap().unwrap() as i32,
            other => panic!("expected ReturnValue handle, got {other:?}"),
        };
        assert!(handle >= 1);

        // sp_execute (12)
        let exec_out = sess
            .execute_rpc(RpcCall {
                proc_name: "sp_execute".into(),
                proc_id: Some(12),
                params: vec![
                    RpcParam::simple(None, SqlValue::Int(handle), pockettsql_types::SqlType::Int, false),
                    RpcParam::simple(
                        Some("@id".into()),
                        SqlValue::Int(2),
                        pockettsql_types::SqlType::Int,
                        false,
                    ),
                ],
            })
            .unwrap();
        let ExecOutput::ResultSet(rs) = exec_out
            .iter()
            .find(|o| matches!(o, ExecOutput::ResultSet(_)))
            .unwrap()
        else {
            unreachable!();
        };
        assert_eq!(rs.rows[0][0], SqlValue::String("two".into()));

        // sp_unprepare (15)
        sess.execute_rpc(RpcCall {
            proc_name: "sp_unprepare".into(),
            proc_id: Some(15),
            params: vec![RpcParam::simple(
                None,
                SqlValue::Int(handle),
                pockettsql_types::SqlType::Int,
                false,
            )],
        })
        .unwrap();

        // sp_prepexec (13)
        let pe_out = sess
            .execute_rpc(RpcCall {
                proc_name: "sp_prepexec".into(),
                proc_id: Some(13),
                params: vec![
                    RpcParam::simple(
                        Some("@handle".into()),
                        SqlValue::Null,
                        pockettsql_types::SqlType::Int,
                        true,
                    ),
                    RpcParam::simple(
                        Some("@params".into()),
                        SqlValue::String("@id INT".into()),
                        pockettsql_types::SqlType::NVarChar(None),
                        false,
                    ),
                    RpcParam::simple(
                        Some("@stmt".into()),
                        SqlValue::String("SELECT V FROM PTest WHERE Id = @id".into()),
                        pockettsql_types::SqlType::NVarChar(None),
                        false,
                    ),
                    RpcParam::simple(
                        Some("@id".into()),
                        SqlValue::Int(1),
                        pockettsql_types::SqlType::Int,
                        false,
                    ),
                ],
            })
            .unwrap();
        let rs_pe = pe_out
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .next()
            .unwrap();
        assert_eq!(rs_pe.rows[0][0], SqlValue::String("one".into()));
    }

    #[test]
    fn engine_v04_udf_triggers_recte_window_forjson_alter_crossdb_globaltemp() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess1 = engine.open_session("master", "sa").unwrap();
        let mut sess2 = engine.open_session("master", "sa").unwrap();

        let out = sess1
            .execute_batch(
                r#"
                CREATE DATABASE OtherDb;
                GO
                USE OtherDb;
                CREATE TABLE dbo.Config (K NVARCHAR(50) PRIMARY KEY, V INT NOT NULL);
                INSERT INTO dbo.Config (K, V) VALUES (N'Bonus', 50);
                GO
                USE master;
                CREATE TABLE dbo.Staff (Id INT IDENTITY(1,1) PRIMARY KEY, Name NVARCHAR(50) NOT NULL, Salary INT NOT NULL);
                CREATE TABLE dbo.AuditLog (Ev NVARCHAR(20) NOT NULL, StaffId INT NOT NULL, OldSal INT NULL, NewSal INT NULL);
                GO

                CREATE OR ALTER FUNCTION dbo.fn_CalcPay(@base INT, @mult INT = 2)
                RETURNS INT
                AS
                BEGIN
                    DECLARE @tot INT = @base * @mult;
                    RETURN @tot;
                END;
                GO

                CREATE FUNCTION dbo.fn_HighEarners(@min INT)
                RETURNS TABLE
                AS
                RETURN (SELECT Id, Name, Salary FROM dbo.Staff WHERE Salary >= @min);
                GO

                CREATE TRIGGER dbo.tr_StaffAudit
                ON dbo.Staff
                AFTER INSERT, UPDATE, DELETE
                AS
                BEGIN
                    INSERT INTO dbo.AuditLog (Ev, StaffId, OldSal, NewSal)
                    SELECT N'INS', i.Id, NULL, i.Salary
                    FROM INSERTED i
                    WHERE NOT EXISTS (SELECT 1 FROM DELETED d WHERE d.Id = i.Id);

                    INSERT INTO dbo.AuditLog (Ev, StaffId, OldSal, NewSal)
                    SELECT N'UPD', i.Id, d.Salary, i.Salary
                    FROM INSERTED i
                    JOIN DELETED d ON d.Id = i.Id;

                    INSERT INTO dbo.AuditLog (Ev, StaffId, OldSal, NewSal)
                    SELECT N'DEL', d.Id, d.Salary, NULL
                    FROM DELETED d
                    WHERE NOT EXISTS (SELECT 1 FROM INSERTED i WHERE i.Id = d.Id);
                END;
                GO

                INSERT INTO dbo.Staff (Name, Salary) VALUES (N'Ada', 100), (N'Bob', 200), (N'Cem', 300);
                UPDATE dbo.Staff SET Salary = 250 WHERE Name = N'Bob';
                DELETE FROM dbo.Staff WHERE Name = N'Ada';

                SELECT Ev, StaffId, OldSal, NewSal FROM dbo.AuditLog ORDER BY Ev, StaffId;
                SELECT Name, dbo.fn_CalcPay(Salary, DEFAULT) AS Doubled FROM dbo.Staff ORDER BY Id;
                SELECT Name FROM dbo.fn_HighEarners(250) ORDER BY Id;

                WITH nums AS (
                    SELECT 1 AS n
                    UNION ALL
                    SELECT n + 1 FROM nums WHERE n < 5
                )
                SELECT n FROM nums ORDER BY n;

                SELECT
                    Id,
                    SUM(Salary) OVER (ORDER BY Id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS Running2,
                    LAG(Salary, 1, 0) OVER (ORDER BY Id) AS PrevSal,
                    NTILE(2) OVER (ORDER BY Id) AS Bucket
                FROM dbo.Staff
                ORDER BY Id;

                SELECT s.Id, s.Name AS [Meta.FullName], s.Salary
                FROM dbo.Staff s
                ORDER BY s.Id
                FOR JSON PATH;

                SELECT s.Name
                FROM dbo.Staff s
                WHERE s.Name = N'Cem'
                FOR JSON PATH, WITHOUT_ARRAY_WRAPPER;

                ALTER TABLE dbo.Staff ALTER COLUMN Name NVARCHAR(200) NOT NULL;
                ALTER TABLE dbo.Staff ADD CONSTRAINT UQ_Staff_Name UNIQUE (Name);
                ALTER TABLE dbo.Staff DROP CONSTRAINT UQ_Staff_Name;

                SELECT c.K, c.V FROM OtherDb.dbo.Config c;

                CREATE TABLE ##GlobalShared (Id INT PRIMARY KEY, Msg NVARCHAR(50));
                INSERT INTO ##GlobalShared (Id, Msg) VALUES (1, N'shared_ok');
                "#,
            )
            .unwrap();

        let sets: Vec<_> = out
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .collect();

        // 0: AuditLog (3 INS + 1 UPD + 1 DEL = 5 rows, sorted by Ev: DEL, INS, INS, INS, UPD)
        assert_eq!(sets[0].rows.len(), 5);
        assert_eq!(sets[0].rows[0][0], SqlValue::String("DEL".into()));
        assert_eq!(sets[0].rows[0][2], SqlValue::Int(100));
        assert_eq!(sets[0].rows[4][0], SqlValue::String("UPD".into()));
        assert_eq!(sets[0].rows[4][2], SqlValue::Int(200));
        assert_eq!(sets[0].rows[4][3], SqlValue::Int(250));

        // 1: Scalar UDF fn_CalcPay
        assert_eq!(sets[1].rows[0][1], SqlValue::Int(500));
        assert_eq!(sets[1].rows[1][1], SqlValue::Int(600));

        // 2: Inline TVF fn_HighEarners(250)
        assert_eq!(sets[2].rows.len(), 2);
        assert_eq!(sets[2].rows[0][0], SqlValue::String("Bob".into()));
        assert_eq!(sets[2].rows[1][0], SqlValue::String("Cem".into()));

        // 3: Recursive CTE 1..5
        assert_eq!(sets[3].rows.len(), 5);
        assert_eq!(sets[3].rows[0][0], SqlValue::Int(1));
        assert_eq!(sets[3].rows[4][0], SqlValue::Int(5));

        // 4: Window frames & analytic types (Bob=250, Cem=300)
        assert_eq!(sets[4].rows[0][1], SqlValue::Int(250));
        assert_eq!(sets[4].rows[0][2], SqlValue::Int(0));
        assert_eq!(sets[4].rows[1][1], SqlValue::Int(550));
        assert_eq!(sets[4].rows[1][2], SqlValue::Int(250));
        assert_eq!(sets[4].rows[1][3], SqlValue::BigInt(2));

        // 5: FOR JSON PATH nested
        let json_arr = sets[5].rows[0][0].to_display_string();
        assert!(json_arr.contains("\"Meta\":{\"FullName\":\"Bob\"}"));
        assert!(json_arr.contains("\"Salary\":300"));

        // 6: FOR JSON PATH WITHOUT_ARRAY_WRAPPER
        let json_single = sets[6].rows[0][0].to_display_string();
        assert!(json_single.starts_with('{') && json_single.contains("Cem"));

        // 7: Cross-DB OtherDb.dbo.Config
        assert_eq!(sets[7].rows[0][0], SqlValue::String("Bonus".into()));
        assert_eq!(sets[7].rows[0][1], SqlValue::Int(50));

        // 8: Global temp table read from ANOTHER session (sess2)
        let s2_out = sess2.execute_batch("SELECT Msg FROM ##GlobalShared WHERE Id = 1; DROP TABLE ##GlobalShared;").unwrap();
        let ExecOutput::ResultSet(s2_rs) = &s2_out[0] else {
            panic!("expected rs from sess2");
        };
        assert_eq!(s2_rs.rows[0][0], SqlValue::String("shared_ok".into()));
    }

    #[test]
    fn engine_statistics_filtered_index_computed_alter_and_rowversion() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                CREATE TABLE dbo.KDomain (
                    Id INT PRIMARY KEY,
                    Name NVARCHAR(128) NULL,
                    IsDeleted BIT NOT NULL DEFAULT 0,
                    Extra NVARCHAR(50) NULL
                );
                INSERT INTO dbo.KDomain (Id, Name, IsDeleted, Extra) VALUES (1, N'Acme', 0, N'E1');

                ALTER TABLE dbo.KDomain ADD [Name_Lower] AS LOWER([Name]);
                ALTER TABLE dbo.KDomain ADD [RowVersion] rowversion NOT NULL;

                CREATE INDEX [IX_KDomain_Name_Lower] ON [KDomain] ([Name_Lower]) INCLUDE ([Extra]) WHERE [IsDeleted] = 0;
                CREATE STATISTICS [ST_KDomain_Name] ON [KDomain] ([Name]) WHERE [IsDeleted] = 0 WITH FULLSCAN;

                SELECT Name_Lower FROM dbo.KDomain WHERE Id = 1;
                SELECT COUNT(*) FROM sys.stats WHERE name = N'ST_KDomain_Name' AND object_id = OBJECT_ID(N'[KDomain]') AND user_created = 1;
                SELECT has_filter, is_disabled FROM sys.indexes WHERE name = N'IX_KDomain_Name_Lower' AND object_id = OBJECT_ID(N'[KDomain]');
                SELECT c.name, ic.key_ordinal, ic.is_descending_key, ic.is_included_column
                FROM sys.indexes i
                JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                WHERE i.name = N'IX_KDomain_Name_Lower' AND i.object_id = OBJECT_ID(N'[KDomain]')
                ORDER BY ic.index_column_id;
                SELECT COUNT(*) FROM sys.computed_columns WHERE object_id = OBJECT_ID(N'[KDomain]') AND name = N'Name_Lower';
                SELECT COUNT(*) FROM sys.default_constraints WHERE parent_object_id = OBJECT_ID(N'[KDomain]') AND OBJECT_NAME(parent_object_id) = N'KDomain';

                DROP STATISTICS [KDomain].[ST_KDomain_Name];
                SELECT COUNT(*) FROM sys.stats WHERE name = N'ST_KDomain_Name' AND object_id = OBJECT_ID(N'[KDomain]');
                "#,
            )
            .unwrap();

        let sets: Vec<_> = out
            .into_iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .collect();

        assert_eq!(sets[0].rows[0][0], SqlValue::String("acme".into()));
        assert_eq!(sets[1].rows[0][0], SqlValue::Int(1));
        assert_eq!(sets[2].rows[0][0], SqlValue::Bit(true));
        assert_eq!(sets[2].rows[0][1], SqlValue::Bit(false));
        assert_eq!(sets[3].rows.len(), 2);
        assert_eq!(sets[3].rows[0][0], SqlValue::String("Name_Lower".into()));
        assert_eq!(sets[3].rows[0][1], SqlValue::TinyInt(1));
        assert_eq!(sets[3].rows[0][3], SqlValue::Bit(false));
        assert_eq!(sets[3].rows[1][0], SqlValue::String("Extra".into()));
        assert_eq!(sets[3].rows[1][1], SqlValue::TinyInt(0));
        assert_eq!(sets[3].rows[1][3], SqlValue::Bit(true));
        assert_eq!(sets[4].rows[0][0], SqlValue::Int(1));
        assert_eq!(sets[5].rows[0][0], SqlValue::Int(1));
        assert_eq!(sets[6].rows[0][0], SqlValue::Int(0));
    }

    #[test]
    fn engine_cast_and_unary_default_constraints_on_create_and_alter() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                CREATE TABLE dbo.DefCastTest (
                    Id INT PRIMARY KEY,
                    Enabled BIT NOT NULL DEFAULT CAST(0 AS BIT),
                    OffsetVal INT NOT NULL DEFAULT (-1)
                );
                ALTER TABLE dbo.DefCastTest ADD [FlagA] BIT NOT NULL DEFAULT CAST(0 AS BIT);
                ALTER TABLE dbo.DefCastTest ADD [FlagB] BIT NOT NULL DEFAULT CAST(1 AS BIT);
                ALTER TABLE dbo.DefCastTest ADD [BigCnt] BIGINT NOT NULL DEFAULT CAST(0 AS BIGINT);

                INSERT INTO dbo.DefCastTest (Id) VALUES (42);
                SELECT Id, Enabled, OffsetVal, FlagA, FlagB, BigCnt FROM dbo.DefCastTest;
                "#,
            )
            .unwrap();

        let rs = out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .unwrap();
        assert_eq!(rs.rows.len(), 1);
        assert_eq!(rs.rows[0][0], SqlValue::Int(42));
        assert_eq!(rs.rows[0][1], SqlValue::Bit(false));
        assert_eq!(rs.rows[0][2], SqlValue::Int(-1));
        assert_eq!(rs.rows[0][3], SqlValue::Bit(false));
        assert_eq!(rs.rows[0][4], SqlValue::Bit(true));
        assert_eq!(rs.rows[0][5], SqlValue::BigInt(0));
    }

    #[test]
    fn engine_login_alter_permissions_authorization_and_sp_addrolemember() {
        let dir = std::env::temp_dir().join(format!("pockettsql_auth_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let inst = Instance::open_dir(&dir).unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                IF NOT EXISTS (SELECT name FROM sys.sql_logins WHERE name = N'tenant_u1')
                BEGIN
                    CREATE LOGIN [tenant_u1] WITH PASSWORD = N'OldPass!123', CHECK_POLICY = OFF, CHECK_EXPIRATION = OFF;
                END
                ELSE
                BEGIN
                    ALTER LOGIN [tenant_u1] WITH PASSWORD = N'NewPass!123';
                END;
                ALTER LOGIN [tenant_u1] WITH PASSWORD = N'UpdatedPass!123', DEFAULT_DATABASE = [master];
                GRANT VIEW ANY DATABASE TO [tenant_u1];
                GRANT CREATE ANY DATABASE TO [tenant_u1] AS [CustomerDbRootRole];
                DENY VIEW ANY DATABASE TO [tenant_u1] CASCADE;
                CREATE DATABASE TenantDb1;
                ALTER AUTHORIZATION ON DATABASE::[TenantDb1] TO [tenant_u1];
                USE TenantDb1;
                CREATE USER [tenant_u1] FOR LOGIN [tenant_u1];
                EXEC sp_addrolemember N'db_owner', N'tenant_u1';
                SELECT SUSER_NAME(owner_sid) AS OwnName, SUSER_SNAME(owner_sid) AS SName FROM sys.databases WHERE name = N'TenantDb1';
                "#,
            )
            .unwrap();

        engine.verify_login("tenant_u1", "UpdatedPass!123").unwrap();

        let mut u_sess = engine.open_session("TenantDb1", "tenant_u1").unwrap();
        let u_out = u_sess.execute_batch("SELECT IS_MEMBER('db_owner');").unwrap();

        let sets: Vec<_> = out
            .into_iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .collect();
        assert_eq!(sets[0].rows.len(), 1);
        assert_eq!(sets[0].rows[0][0], SqlValue::String("sa".into()));
        assert_eq!(sets[0].rows[0][1], SqlValue::String("sa".into()));

        let u_rs = u_out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .unwrap();
        assert_eq!(u_rs.rows[0][0], SqlValue::Int(1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_syslanguages_and_set_language_var_preamble() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                SELECT @@LANGUAGE AS InitLang;
                DECLARE @languagename nvarchar(max);
                SELECT @languagename = name FROM syslanguages WHERE lcid = 1055;
                IF (@languagename IS NOT NULL)
                BEGIN
                    SET LANGUAGE @languagename;
                END
                SELECT @@LANGUAGE AS AfterLang;
                "#,
            )
            .unwrap();

        let sets: Vec<_> = out
            .into_iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .collect();
        assert_eq!(sets[0].rows[0][0], SqlValue::String("us_english".into()));
        assert_eq!(sets[1].rows[0][0], SqlValue::String("Türkçe".into()));
    }

    #[test]
    fn engine_apply_and_values_with_guid_and_blob_columns() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                CREATE TABLE dbo.UsersA (
                    Id UNIQUEIDENTIFIER PRIMARY KEY,
                    Name NVARCHAR(50) NOT NULL,
                    RawBytes VARBINARY(16) NULL
                );
                CREATE TABLE dbo.DomainsA (
                    Id UNIQUEIDENTIFIER PRIMARY KEY,
                    ParentId UNIQUEIDENTIFIER NULL,
                    Name NVARCHAR(50) NOT NULL,
                    RawBytes VARBINARY(16) NULL,
                    RowVer ROWVERSION NOT NULL
                );
                DECLARE @u1 UNIQUEIDENTIFIER = N'11111111-2222-3333-4444-555555555555';
                DECLARE @u2 UNIQUEIDENTIFIER = N'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee';
                DECLARE @d1 UNIQUEIDENTIFIER = N'99999999-8888-7777-6666-555555555555';
                INSERT INTO dbo.UsersA (Id, Name, RawBytes) VALUES
                    (@u1, N'matched', 0xDEADBEEF),
                    (@u2, N'unmatched', NULL);
                INSERT INTO dbo.DomainsA (Id, ParentId, Name, RawBytes) VALUES
                    (@d1, NULL, N'matched', 0xCAFEBABE);

                SELECT u.Id, oa.Id AS DomId, oa.ParentId, oa.RawBytes, oa.RowVer, oa.Name
                FROM dbo.UsersA u
                OUTER APPLY (
                    SELECT TOP(1) d.Id, d.ParentId, d.RawBytes, d.RowVer, d.Name
                    FROM dbo.DomainsA d
                    WHERE d.Name = u.Name
                ) oa
                ORDER BY u.Name;

                SELECT v.g, v.b
                FROM dbo.UsersA u
                CROSS APPLY (VALUES (u.Id, u.RawBytes)) AS v(g, b)
                WHERE u.Name = N'matched';
                "#,
            )
            .unwrap();

        let sets: Vec<_> = out
            .into_iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .collect();
        assert_eq!(sets[0].rows.len(), 2);
        // matched row
        assert!(matches!(sets[0].rows[0][0], SqlValue::Guid(_)));
        assert!(matches!(sets[0].rows[0][1], SqlValue::Guid(_)));
        assert_eq!(sets[0].rows[0][2], SqlValue::Null);
        assert_eq!(sets[0].rows[0][3], SqlValue::Binary(vec![0xCA, 0xFE, 0xBA, 0xBE]));
        assert!(matches!(sets[0].rows[0][4], SqlValue::Binary(ref b) if b.len() == 8));
        assert_eq!(sets[0].rows[0][5], SqlValue::String("matched".into()));
        // unmatched OUTER APPLY row -> all NULLs
        assert!(matches!(sets[0].rows[1][0], SqlValue::Guid(_)));
        assert_eq!(sets[0].rows[1][1], SqlValue::Null);
        assert_eq!(sets[0].rows[1][3], SqlValue::Null);
        assert_eq!(sets[0].rows[1][5], SqlValue::Null);
        // CROSS APPLY (VALUES ...)
        assert_eq!(sets[1].rows.len(), 1);
        assert!(matches!(sets[1].rows[0][0], SqlValue::Guid(_)));
        assert_eq!(sets[1].rows[0][1], SqlValue::Binary(vec![0xDE, 0xAD, 0xBE, 0xEF]));
    }

    #[test]
    fn engine_insert_and_delete_table_hints() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                CREATE TABLE dbo.HintTbl (Id INT PRIMARY KEY, Val NVARCHAR(20) NOT NULL);
                INSERT INTO dbo.HintTbl WITH (ROWLOCK) (Id, Val) (SELECT 1, N'a');
                INSERT TOP (1) INTO dbo.HintTbl WITH (ROWLOCK, READPAST) (Id, Val) VALUES (2, N'b');
                DELETE TOP (1) FROM dbo.HintTbl WITH (ROWLOCK, READPAST) WHERE Id = 1;
                DELETE FROM dbo.HintTbl (NOLOCK) WHERE Id = 999;
                SELECT Id, Val FROM dbo.HintTbl ORDER BY Id;
                "#,
            )
            .unwrap();

        let sets: Vec<_> = out
            .into_iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .collect();
        assert_eq!(sets[0].rows.len(), 1);
        assert_eq!(sets[0].rows[0][0], SqlValue::Int(2));
        assert_eq!(sets[0].rows[0][1], SqlValue::String("b".into()));
    }

    #[test]
    fn engine_fn_listextendedproperty_and_extended_props_script() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                CREATE TABLE dbo.Customer (
                    Id INT PRIMARY KEY,
                    Name NVARCHAR(50) NOT NULL
                );
                EXEC sys.sp_addextendedproperty
                    @name = N'Id',
                    @value = N'tbl-cust-id',
                    @level0type = N'Schema', @level0name = N'dbo',
                    @level1type = N'Table', @level1name = N'Customer';
                EXEC sys.sp_addextendedproperty
                    @name = N'Id',
                    @value = N'col-cust-id',
                    @level0type = N'Schema', @level0name = N'dbo',
                    @level1type = N'Table', @level1name = N'Customer',
                    @level2type = N'Column', @level2name = N'Id';
                EXEC sys.sp_addextendedproperty
                    @name = N'KuikaType',
                    @value = N'string',
                    @level0type = N'Schema', @level0name = N'dbo',
                    @level1type = N'Table', @level1name = N'Customer',
                    @level2type = N'Column', @level2name = N'Name';

                IF NOT EXISTS (SELECT TABLE_NAME FROM INFORMATION_SCHEMA.tables WHERE TABLE_NAME = N'KExtendedProperty')
                begin
                    create table KExtendedProperty
                    (
                        Id uniqueidentifier not null constraint PK_KExtendedProperty primary key,
                        SchemaName nvarchar(250),
                        PropLevel nvarchar(250),
                        TableName nvarchar(250),
                        ColumnName nvarchar(250),
                        PropName nvarchar(500),
                        PropValue nvarchar(500)
                    )

                    INSERT INTO KExtendedProperty WITH (ROWLOCK) (Id, SchemaName, PropLevel, TableName, ColumnName, PropName, PropValue)
                        (SELECT NEWID(),
                                ExistingProps.schemaname,
                                ExistingProps.proplevel,
                                ExistingProps.tablename,
                                ExistingProps.columnname,
                                ExistingProps.propname,
                                ExistingProps.propvalue
                         FROM (select t.TABLE_SCHEMA schemaname,
                                      'Column' proplevel,
                                      t.TABLE_NAME COLLATE Latin1_General_CI_AI tablename,
                                      t2.objname columnname,
                                      'Id' propname,
                                      CAST(t2.value AS NVARCHAR(MAX)) propvalue
                               from INFORMATION_SCHEMA.TABLES as t
                                        cross apply (select *
                                                     from sys.fn_listextendedproperty(N'Id', N'Schema', t.TABLE_SCHEMA, N'table',
                                                                                      t.TABLE_NAME,
                                                                                      N'Column', default)) as t2
                               union all
                               select t.TABLE_SCHEMA schemaname,
                                      'Column' proplevel,
                                      t.TABLE_NAME COLLATE Latin1_General_CI_AI tablename,
                                      t3.objname columnname,
                                      'KuikaType' propname,
                                      CAST(t3.value AS NVARCHAR(MAX)) propvalue
                               from INFORMATION_SCHEMA.TABLES as t
                                        cross apply (select *
                                                     from sys.fn_listextendedproperty(N'KuikaType', N'Schema', t.TABLE_SCHEMA,
                                                                                      N'table',
                                                                                      t.TABLE_NAME,
                                                                                      N'Column', default)) as t3
                               union all
                               select schemas.TABLE_SCHEMA schemaname,
                                      'Table' proplevel,
                                      tableProbs.objname COLLATE Latin1_General_CI_AI tablename,
                                      null as columnname,
                                      'Id' propname,
                                      CAST(tableProbs.value AS NVARCHAR(MAX)) propvalue
                               FROM (select * from INFORMATION_SCHEMA.TABLES where TABLE_NAME != 'KExtendedProperty') schemas
                                        CROSS APPLY (select *
                                                     from sys.fn_listextendedproperty(N'Id', N'Schema', schemas.TABLE_SCHEMA,
                                                                                      N'table', schemas.TABLE_NAME, null,
                                                                                      null)) tableProbs) ExistingProps
                                  LEFT JOIN KExtendedProperty ke WITH (NOLOCK)
                                            on ke.SchemaName = ExistingProps.schemaname and ke.PropLevel = ExistingProps.proplevel
                                                and ke.TableName = ExistingProps.tablename and
                                               ISNULL(ke.ColumnName, '') COLLATE Latin1_General_CI_AI =
                                               ISNULL(ExistingProps.columnname, '') and
                                               ke.PropName = ExistingProps.propname
                         WHERE ke.PropValue IS NULL);
                end

                SELECT PropLevel, TableName, ColumnName, PropName, PropValue
                FROM KExtendedProperty
                ORDER BY PropLevel, PropName;

                SELECT fn.objtype, fn.objname, fn.name, fn.value
                FROM INFORMATION_SCHEMA.TABLES t
                CROSS APPLY sys.fn_listextendedproperty(N'KuikaType', N'Schema', t.TABLE_SCHEMA, N'Table', t.TABLE_NAME, N'Column', DEFAULT) fn;
                "#,
            )
            .unwrap();

        let sets: Vec<_> = out
            .into_iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .collect();
        assert_eq!(sets[0].rows.len(), 3);
        assert_eq!(sets[0].rows[0][0], SqlValue::String("Column".into()));
        assert_eq!(sets[0].rows[0][1], SqlValue::String("Customer".into()));
        assert_eq!(sets[0].rows[0][2], SqlValue::String("Id".into()));
        assert_eq!(sets[0].rows[0][3], SqlValue::String("Id".into()));
        assert_eq!(sets[0].rows[0][4], SqlValue::String("col-cust-id".into()));

        assert_eq!(sets[0].rows[1][0], SqlValue::String("Column".into()));
        assert_eq!(sets[0].rows[1][2], SqlValue::String("Name".into()));
        assert_eq!(sets[0].rows[1][3], SqlValue::String("KuikaType".into()));
        assert_eq!(sets[0].rows[1][4], SqlValue::String("string".into()));

        assert_eq!(sets[0].rows[2][0], SqlValue::String("Table".into()));
        assert_eq!(sets[0].rows[2][1], SqlValue::String("Customer".into()));
        assert_eq!(sets[0].rows[2][2], SqlValue::Null);
        assert_eq!(sets[0].rows[2][4], SqlValue::String("tbl-cust-id".into()));

        assert_eq!(sets[1].rows.len(), 1);
        assert_eq!(sets[1].rows[0][0], SqlValue::String("COLUMN".into()));
        assert_eq!(sets[1].rows[0][1], SqlValue::String("Name".into()));
        assert_eq!(sets[1].rows[0][2], SqlValue::String("KuikaType".into()));
        assert_eq!(sets[1].rows[0][3], SqlValue::String("string".into()));
    }

    #[test]
    fn engine_cross_connection_sysdatabases_cache_sync() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess_m = engine.open_session("master", "sa").unwrap();
        sess_m.execute_batch("CREATE DATABASE [DbA];").unwrap();

        let mut sess_a = engine.open_session("DbA", "sa").unwrap();
        sess_m.execute_batch("CREATE DATABASE [DbB];").unwrap();

        let out1 = sess_a
            .execute_batch("SELECT COUNT(name) FROM master.dbo.sysdatabases WHERE name = N'DbB';")
            .unwrap();
        let rs1 = match &out1[0] {
            ExecOutput::ResultSet(rs) => rs,
            other => panic!("unexpected output: {other:?}"),
        };
        assert_eq!(rs1.rows[0][0], SqlValue::Int(1));

        sess_m.execute_batch("DROP DATABASE [DbB];").unwrap();
        let out2 = sess_a
            .execute_batch("SELECT COUNT(name) FROM master.dbo.sysdatabases WHERE name = N'DbB';")
            .unwrap();
        let rs2 = match &out2[0] {
            ExecOutput::ResultSet(rs) => rs,
            other => panic!("unexpected output: {other:?}"),
        };
        assert_eq!(rs2.rows[0][0], SqlValue::Int(0));
    }

    #[test]
    fn engine_guid_and_decimal_in_list_and_between() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                r#"
                CREATE TABLE dbo.GuidItems (
                    Id UNIQUEIDENTIFIER PRIMARY KEY,
                    Name NVARCHAR(20) NOT NULL,
                    Amt DECIMAL(18, 2) NOT NULL
                );
                INSERT INTO dbo.GuidItems (Id, Name, Amt) VALUES
                    ('11111111-1111-1111-1111-111111111111', N'one', '10.50'),
                    ('22222222-2222-2222-2222-222222222222', N'two', '15.25'),
                    ('33333333-3333-3333-3333-333333333333', N'three', '25.00');

                SELECT Name FROM dbo.GuidItems
                WHERE Id IN ('11111111-1111-1111-1111-111111111111', '33333333-3333-3333-3333-333333333333')
                ORDER BY Name;

                SELECT Name FROM dbo.GuidItems
                WHERE Id NOT IN ('11111111-1111-1111-1111-111111111111', '33333333-3333-3333-3333-333333333333');

                SELECT Name FROM dbo.GuidItems
                WHERE Amt BETWEEN '10.50' AND '20.00'
                ORDER BY Name;
                "#,
            )
            .unwrap();

        let sets: Vec<_> = out
            .into_iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .collect();
        assert_eq!(sets[0].rows.len(), 2);
        assert_eq!(sets[0].rows[0][0], SqlValue::String("one".into()));
        assert_eq!(sets[0].rows[1][0], SqlValue::String("three".into()));
        assert_eq!(sets[1].rows.len(), 1);
        assert_eq!(sets[1].rows[0][0], SqlValue::String("two".into()));
        assert_eq!(sets[2].rows.len(), 2);
        assert_eq!(sets[2].rows[0][0], SqlValue::String("one".into()));
        assert_eq!(sets[2].rows[1][0], SqlValue::String("two".into()));
    }

    #[test]
    fn engine_select_top_assign_and_rowcount_screen_bookkeeping() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        sess.execute_batch(
            r#"
            CREATE TABLE dbo.KScreenDesignInUseData (
                Id UNIQUEIDENTIFIER PRIMARY KEY,
                KScreenDesign_Id UNIQUEIDENTIFIER NOT NULL,
                CreatedUser_Id UNIQUEIDENTIFIER NULL
            );
            "#,
        )
        .unwrap();

        let screen_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let user_id = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
        let other_1 = "11111111-1111-1111-1111-111111111111";
        let other_2 = "22222222-2222-2222-2222-222222222222";
        let other_3 = "33333333-3333-3333-3333-333333333333";

        let run_bookkeeping = |sess: &mut Session| -> Vec<Vec<SqlValue>> {
            let sql = format!(
                r#"
                SET NOCOUNT ON;
                EXEC sys.sp_set_session_context N'UserId', '{user_id}';
                DECLARE @InUseCount int = 0;
                DECLARE @InUseBy uniqueidentifier = NULL;
                BEGIN TRANSACTION;
                SELECT TOP (2) @InUseBy = [CreatedUser_Id]
                FROM [KScreenDesignInUseData]
                WHERE [KScreenDesign_Id] = '{screen_id}' AND ([CreatedUser_Id] <> '{user_id}' OR [CreatedUser_Id] IS NULL);
                SET @InUseCount = @@ROWCOUNT;
                COMMIT TRANSACTION;
                SELECT @InUseCount AS [InUseCount], @InUseBy AS [InUseBy];
                "#
            );
            let sets: Vec<_> = sess
                .execute_batch(&sql)
                .unwrap()
                .into_iter()
                .filter_map(|o| match o {
                    ExecOutput::ResultSet(rs) => Some(rs),
                    _ => None,
                })
                .collect();
            assert_eq!(sets.len(), 1, "expected only the final resultset");
            let col_names: Vec<_> = sets[0].columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(col_names, vec!["InUseCount", "InUseBy"]);
            sets[0].rows.clone()
        };

        // 0 matching rows
        let rows0 = run_bookkeeping(&mut sess);
        assert_eq!(rows0[0][0], SqlValue::Int(0));
        assert_eq!(rows0[0][1], SqlValue::Null);

        // 1 matching row
        sess.execute_batch(&format!(
            "INSERT INTO dbo.KScreenDesignInUseData (Id, KScreenDesign_Id, CreatedUser_Id) VALUES ('{other_1}', '{screen_id}', '{other_1}');"
        ))
        .unwrap();
        let rows1 = run_bookkeeping(&mut sess);
        assert_eq!(rows1[0][0], SqlValue::Int(1));
        assert!(matches!(rows1[0][1], SqlValue::Guid(_)));

        // 3 matching rows -> capped at TOP (2)
        sess.execute_batch(&format!(
            "INSERT INTO dbo.KScreenDesignInUseData (Id, KScreenDesign_Id, CreatedUser_Id) VALUES ('{other_2}', '{screen_id}', '{other_2}'), ('{other_3}', '{screen_id}', '{other_3}');"
        ))
        .unwrap();
        let rows3 = run_bookkeeping(&mut sess);
        assert_eq!(rows3[0][0], SqlValue::Int(2));
        assert!(matches!(rows3[0][1], SqlValue::Guid(_)));
    }

    #[test]
    fn engine_kuika_sqlserver_scripts_schema_fk_and_deps() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        sess.execute_batch(
            r#"
            CREATE SCHEMA [app_1];
            CREATE TABLE dbo.KExtendedProperty (
                Id UNIQUEIDENTIFIER PRIMARY KEY,
                SchemaName NVARCHAR(128) NOT NULL,
                TableName NVARCHAR(128) NOT NULL,
                PropLevel NVARCHAR(64) NOT NULL,
                PropName NVARCHAR(128) NOT NULL,
                PropValue NVARCHAR(256) NULL,
                ColumnName NVARCHAR(128) NULL
            );
            CREATE TABLE [app_1].[ParentTbl] (
                Id BIGINT IDENTITY(1,1) PRIMARY KEY,
                Code NVARCHAR(32) NOT NULL UNIQUE
            );
            CREATE TABLE [app_1].[ChildTbl] (
                Id INT PRIMARY KEY,
                ParentId BIGINT NOT NULL REFERENCES [app_1].[ParentTbl](Id),
                Title NVARCHAR(100) NOT NULL,
                Notes NVARCHAR(MAX) NULL,
                Amount DECIMAL(18, 2) NOT NULL DEFAULT (0),
                Sku NVARCHAR(20) NOT NULL UNIQUE
            );
            INSERT INTO dbo.KExtendedProperty (Id, SchemaName, TableName, PropLevel, PropName, PropValue, ColumnName)
            VALUES
                ('11111111-1111-1111-1111-111111111111', N'app_1', N'ChildTbl', N'Table', N'Id', N'tbl-child-id', NULL),
                ('22222222-2222-2222-2222-222222222222', N'app_1', N'ChildTbl', N'Column', N'KuikaType', N'Image', N'Title');
            "#,
        )
        .unwrap();

        sess.execute_batch(
            r#"
            CREATE PROCEDURE [app_1].[usp_GetChild] AS
            BEGIN
                SELECT Id, Title FROM [app_1].[ChildTbl];
            END;
            "#,
        )
        .unwrap();

        // 1. Exact GetSchemaForExternal query with INFORMATION_SCHEMA.COLUMNS.CHARACTER_MAXIMUM_LENGTH
        let out_schema = sess
            .execute_batch(
                r#"
                DECLARE @projectSchema NVARCHAR(128) = N'app_1';
                ;WITH ConstraintCols AS (
                    SELECT ic.object_id, ic.column_id,
                           MAX(CASE WHEN i.is_primary_key = 1 THEN 1 END)       AS isPk,
                           MAX(CASE WHEN i.is_unique_constraint = 1 THEN 1 END) AS isUnique
                    FROM sys.indexes i
                    INNER JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                    WHERE i.is_primary_key = 1 OR i.is_unique_constraint = 1
                    GROUP BY ic.object_id, ic.column_id
                ),
                TableIds AS (
                    SELECT SchemaName, TableName, MIN(PropValue) AS tableid
                    FROM KExtendedProperty WITH (NOLOCK)
                    WHERE PropLevel = 'Table' AND PropName = 'Id'
                    GROUP BY SchemaName, TableName
                )
                SELECT C.TABLE_SCHEMA AS tableschema,
                       C.TABLE_NAME   AS tablename,
                       TID1.tableid   AS tableid,
                       C.COLUMN_NAME  AS columnname,
                       CASE WHEN col.is_identity = 1 AND C.DATA_TYPE = 'bigint'
                            THEN 'bigint identity(1,1) not'
                            ELSE C.DATA_TYPE
                       END                                     AS datatype,
                       C.CHARACTER_MAXIMUM_LENGTH              AS maxlenght,
                       T.TABLE_TYPE                            AS tabletype,
                       cc.isPk                                 AS isPk,
                       CAST(col.is_identity AS int)            AS isidentity,
                       C.COLUMN_DEFAULT                        AS columndefault,
                       C.IS_NULLABLE                           AS isnullable,
                       cc.isUnique                             AS isUnique,
                       COALESCE(C.NUMERIC_SCALE, -1)           AS decimalscale,
                       CAST(ISNULL(col.is_identity, 0) AS bit) AS isAutoIncremented
                FROM INFORMATION_SCHEMA.COLUMNS C
                LEFT JOIN INFORMATION_SCHEMA.TABLES T
                       ON T.TABLE_NAME = C.TABLE_NAME AND T.TABLE_SCHEMA = C.TABLE_SCHEMA
                LEFT JOIN sys.tables st
                       ON st.name = C.TABLE_NAME AND st.schema_id = SCHEMA_ID(C.TABLE_SCHEMA)
                LEFT JOIN sys.columns col
                       ON col.object_id = st.object_id AND col.name = C.COLUMN_NAME
                LEFT JOIN ConstraintCols cc
                       ON cc.object_id = col.object_id AND cc.column_id = col.column_id
                LEFT JOIN TableIds TID1
                       ON TID1.TableName  = C.TABLE_NAME   COLLATE SQL_Latin1_General_CP1_CI_AS
                      AND TID1.SchemaName = C.TABLE_SCHEMA COLLATE SQL_Latin1_General_CP1_CI_AS
                WHERE C.TABLE_SCHEMA != 'wfc'
                  AND (C.TABLE_SCHEMA = 'dbo' OR C.TABLE_SCHEMA IN (@projectSchema))
                  AND NOT (C.TABLE_NAME LIKE 'QRTZ_%')
                  AND C.TABLE_NAME  NOT IN ('__EFMigrationsHistory', 'KExtendedProperty')
                  AND C.COLUMN_NAME NOT IN ('Timestamp')
                ORDER BY tablename, columnname, tableschema;
                "#,
            )
            .unwrap();
        let rs_schema = out_schema
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .expect("schema resultset");
        assert!(!rs_schema.rows.is_empty());

        let find_col = |tbl: &str, col: &str| {
            rs_schema
                .rows
                .iter()
                .find(|r| {
                    r[1].to_display_string().eq_ignore_ascii_case(tbl)
                        && r[3].to_display_string().eq_ignore_ascii_case(col)
                })
                .unwrap_or_else(|| panic!("missing row for {tbl}.{col}"))
        };

        let r_title = find_col("ChildTbl", "Title");
        assert_eq!(r_title[2], SqlValue::String("tbl-child-id".into()));
        assert_eq!(r_title[5], SqlValue::Int(100)); // maxlenght
        assert_eq!(r_title[12], SqlValue::Int(-1)); // decimalscale

        let r_notes = find_col("ChildTbl", "Notes");
        assert_eq!(r_notes[5], SqlValue::Int(-1)); // NVARCHAR(MAX)

        let r_amt = find_col("ChildTbl", "Amount");
        assert_eq!(r_amt[5], SqlValue::Null); // DECIMAL -> maxlenght NULL
        assert_eq!(r_amt[12], SqlValue::Int(2)); // decimalscale

        let r_id = find_col("ChildTbl", "Id");
        assert_eq!(r_id[7], SqlValue::Int(1)); // isPk
        assert_eq!(r_id[12], SqlValue::Int(0)); // INT decimalscale

        let r_sku = find_col("ChildTbl", "Sku");
        assert_eq!(r_sku[11], SqlValue::Int(1)); // isUnique

        let r_pid = find_col("ParentTbl", "Id");
        assert_eq!(r_pid[4], SqlValue::String("bigint identity(1,1) not".into()));
        assert_eq!(r_pid[8], SqlValue::Int(1)); // isidentity

        // 2. CheckSum & SchemaFingerprint
        let out_chk = sess
            .execute_batch(
                r#"
                SELECT CHECKSUM_AGG(CHECKSUM(concat(TABLE_NAME,COLUMN_NAME),COLUMN_NAME, DATA_TYPE, IS_NULLABLE, CHARACTER_MAXIMUM_LENGTH,COLUMN_DEFAULT,NUMERIC_SCALE))
                FROM INFORMATION_SCHEMA.COLUMNS;
                SELECT CHECKSUM_AGG(t.x) FROM (
                    SELECT CHECKSUM(o.name, o.schema_id, c.name, c.column_id, c.system_type_id, c.user_type_id, c.max_length, c.precision, c.scale, c.is_nullable, c.is_identity, c.is_computed, c.default_object_id) AS x
                    FROM sys.columns c
                    INNER JOIN sys.objects o ON o.object_id = c.object_id
                    WHERE o.is_ms_shipped = 0
                    UNION ALL
                    SELECT CHECKSUM(o.object_id, o.name, o.schema_id, o.type, o.parent_object_id)
                    FROM sys.objects o
                    WHERE o.is_ms_shipped = 0
                ) t;
                "#,
            )
            .unwrap();
        let chk_sets: Vec<_> = out_chk
            .into_iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .collect();
        assert_eq!(chk_sets.len(), 2);
        assert_ne!(chk_sets[0].rows[0][0], SqlValue::Null);
        assert_ne!(chk_sets[1].rows[0][0], SqlValue::Null);

        // 3. GetForeignKeys with CROSS APPLY (... FOR XML PATH('')) D (column_names)
        let out_fk = sess
            .execute_batch(
                r#"
                DECLARE @projectSchema NVARCHAR(128) = N'app_1';
                select fk_tab.name as tablename, scfk.name as tableschema, pk_tab.name as ref_tablename, scpk.name as ref_tableschema,
                       substring(column_names, 1, len(column_names)-1) as [fk_column],
                       substring(ref_column_names, 1, len(ref_column_names)-1) as [ref_column],
                       fk.name as fk_constraint_name
                from sys.foreign_keys fk
                inner join sys.tables fk_tab on fk_tab.object_id = fk.parent_object_id
                inner join sys.tables pk_tab on pk_tab.object_id = fk.referenced_object_id
                inner join sys.schemas scfk on fk_tab.schema_id = scfk.schema_id
                inner join sys.schemas scpk on pk_tab.schema_id = scpk.schema_id
                cross apply (
                    select col.[name] + ', '
                    from sys.foreign_key_columns fk_c
                    inner join sys.columns col on fk_c.parent_object_id = col.object_id and fk_c.parent_column_id = col.column_id
                    where fk_c.parent_object_id = fk_tab.object_id and fk_c.constraint_object_id = fk.object_id
                    order by col.column_id
                    for xml path ('')
                ) D (column_names)
                cross apply (
                    select rcol.[name] + ', '
                    from sys.foreign_key_columns rfk_c
                    inner join sys.columns rcol on rfk_c.referenced_object_id = rcol.object_id and rfk_c.referenced_column_id = rcol.column_id
                    where rfk_c.referenced_object_id = pk_tab.object_id and rfk_c.constraint_object_id = fk.object_id
                    order by rcol.column_id
                    for xml path ('')
                ) R (ref_column_names)
                where NOT (fk.name like ('FK_QRTZ_%'))
                  and scfk.name in ('dbo', @projectSchema)
                  and fk_tab.name not in ('__EFMigrationsHistory')
                  and pk_tab.name not in ('__EFMigrationsHistory')
                order by scfk.name, fk_tab.name, fk.name;
                "#,
            )
            .unwrap();
        let rs_fk = out_fk
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .expect("fk resultset");
        assert_eq!(rs_fk.rows.len(), 1);
        assert_eq!(rs_fk.rows[0][0], SqlValue::String("ChildTbl".into()));
        assert_eq!(rs_fk.rows[0][2], SqlValue::String("ParentTbl".into()));
        assert_eq!(rs_fk.rows[0][4], SqlValue::String("ParentId".into()));
        assert_eq!(rs_fk.rows[0][5], SqlValue::String("Id".into()));

        // 4. GetImageFields (sys.sql_dependencies + sys.procedures + sys.tables)
        let out_deps = sess
            .execute_batch(
                r#"
                DECLARE @projectSchema NVARCHAR(128) = N'app_1';
                select DISTINCT '' spname, @projectSchema as tableschema, tbl.name tablename, e.ColumnName columnname, e.PropValue kuikatype
                from sys.tables as tbl
                cross apply (select * from KExtendedProperty WITH (NOLOCK) where SchemaName = @projectSchema and TableName = tbl.name and PropLevel = 'Column' and PropName = 'KuikaType') e
                where e.PropValue = 'Image'
                UNION ALL
                select DISTINCT p.name spname, @projectSchema as tableschema, t.name tablename, e.ColumnName columnname, e.PropValue kuikatype
                FROM sys.sql_dependencies d
                INNER JOIN sys.procedures p ON p.object_id = d.object_id
                INNER JOIN sys.tables     t ON t.object_id = d.referenced_major_id
                cross apply (select * from KExtendedProperty WITH (NOLOCK) where SchemaName = @projectSchema and TableName = t.name and PropLevel = 'Column' and PropName = 'KuikaType') e
                where e.PropValue = 'Image';
                "#,
            )
            .unwrap();
        let rs_deps = out_deps
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .expect("deps resultset");
        assert_eq!(rs_deps.rows.len(), 2);

        // 5. ThirdPartyDbColumnsByObjectId
        let out_tp = sess
            .execute_batch(
                r#"
                ;WITH ConstraintCols AS (
                    SELECT ic.object_id, ic.column_id,
                           MAX(CASE WHEN i.is_primary_key = 1 THEN 1 END)       AS isPk,
                           MAX(CASE WHEN i.is_unique_constraint = 1 THEN 1 END) AS isUnique
                    FROM sys.indexes i
                    INNER JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                    WHERE i.is_primary_key = 1 OR i.is_unique_constraint = 1
                    GROUP BY ic.object_id, ic.column_id
                )
                SELECT s.name AS tableschema,
                       o.name AS tablename,
                       c.name AS columnname,
                       ISNULL(sty.name, ty.name) AS datatype,
                       CASE WHEN c.system_type_id IN (167, 175, 165, 173) THEN CAST(c.max_length AS int)
                            WHEN c.system_type_id IN (231, 239) THEN CASE WHEN c.max_length = -1 THEN -1 ELSE c.max_length / 2 END
                            WHEN c.system_type_id IN (35, 34) THEN 2147483647
                            WHEN c.system_type_id = 99 THEN 1073741823
                            WHEN c.system_type_id = 241 THEN -1
                            WHEN c.system_type_id IN (98, 240) THEN COLUMNPROPERTY(c.object_id, c.name, 'charmaxlen')
                            ELSE NULL END AS maxlenght,
                       CONVERT(nvarchar(4000), dc.definition) AS columndefault
                FROM sys.objects o
                JOIN sys.schemas s ON s.schema_id = o.schema_id
                JOIN sys.columns c ON c.object_id = o.object_id
                JOIN sys.types ty ON ty.user_type_id = c.user_type_id
                LEFT JOIN sys.types sty ON sty.user_type_id = c.system_type_id
                LEFT JOIN sys.default_constraints dc ON dc.object_id = c.default_object_id
                LEFT JOIN ConstraintCols cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id
                WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 AND s.name = 'app_1'
                ORDER BY tablename, columnname;
                "#,
            )
            .unwrap();
        let rs_tp = out_tp
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .expect("thirdparty resultset");
        assert_eq!(rs_tp.rows.len(), 8);

        // 6. GetExtendedPropsWithSchema (3-way UNION ALL ... ORDER BY output aliases colliding with KExtendedProperty columns)
        sess.execute_batch(
            r#"
            INSERT INTO dbo.KExtendedProperty (Id, SchemaName, TableName, PropLevel, PropName, PropValue, ColumnName)
            VALUES ('33333333-3333-3333-3333-333333333333', N'app_1', N'ChildTbl', N'Column', N'Id', N'col-title-id', N'Title');
            "#,
        )
        .unwrap();

        let out_ext = sess
            .execute_batch(
                r#"
                DECLARE @projectSchema NVARCHAR(128) = N'app_1';
                select t.TABLE_NAME COLLATE Latin1_General_CI_AI tablename, 'COLUMN' as objtype, t2.ColumnName as objname, t2.PropValue as value
                from INFORMATION_SCHEMA.TABLES as t
                cross apply (select * from KExtendedProperty WITH (NOLOCK) where TableName = t.TABLE_NAME and SchemaName = t.TABLE_SCHEMA and PropName = 'Id' and PropLevel = 'Column') as t2
                where t.TABLE_SCHEMA in ('dbo', @projectSchema)
                union all
                select t.TABLE_NAME COLLATE Latin1_General_CI_AI tablename, 'KUIKA_TYPE' objtype, t3.ColumnName as objname, t3.PropValue as value
                from INFORMATION_SCHEMA.TABLES as t
                cross apply (select * from KExtendedProperty WITH (NOLOCK) where TableName = t.TABLE_NAME and SchemaName = t.TABLE_SCHEMA and PropLevel = 'Column' and PropName = 'KuikaType') as t3
                where t.TABLE_SCHEMA in ('dbo', @projectSchema)
                union all
                select TableName COLLATE Latin1_General_CI_AI tablename, 'TABLE', TableName as objname, PropValue as value
                from KExtendedProperty WITH (NOLOCK) where PropName = 'Id' and PropLevel = 'Table' and (SchemaName = @projectSchema or SchemaName = 'dbo')
                order by tablename, objtype, objname, value;
                "#,
            )
            .unwrap();
        let rs_ext = out_ext
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .expect("extended props resultset");
        assert_eq!(rs_ext.rows.len(), 3);
        assert_eq!(rs_ext.rows[0][1], SqlValue::String("COLUMN".into()));
        assert_eq!(rs_ext.rows[1][1], SqlValue::String("KUIKA_TYPE".into()));
        assert_eq!(rs_ext.rows[2][1], SqlValue::String("TABLE".into()));
    }

    #[test]
    fn v050_sp_helptext_2_cursor_syscomments_raiserror_and_unicode() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE DATABASE HelpTextDb; USE HelpTextDb;")
            .unwrap();

        // Create a sample procedure to inspect
        sess.execute_batch(
            "CREATE PROCEDURE dbo.usp_Demo @x INT AS BEGIN\r\nSELECT @x + 1;\r\nEND",
        )
        .unwrap();

        // Create a scalar function without AS + using Turkish identifier & NBSP
        sess.execute_batch(
            "CREATE FUNCTION [dbo].[fn_NoAs](\u{00A0}@değer INT)\r\nRETURNS INT\r\nBEGIN\r\nRETURN @değer * 2;\r\nEND",
        )
        .unwrap();

        let fn_rs = sess.execute_batch("SELECT dbo.fn_NoAs(21) AS DoubleVal;").unwrap();
        let fn_val = fn_rs
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs.rows[0][0].clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(fn_val, SqlValue::Int(42));

        // Create a sp_helptext_2-style procedure exercising FOR READ ONLY, 'count'=..., syscomments/sysobjects, RAISERROR(..., -1, -1, ...)
        sess.execute_batch(
            r#"
            CREATE OR ALTER PROCEDURE [dbo].[sp_helptext_2]
                @objname nvarchar(776),
                @columnname sysname = NULL
            AS
            SET NOCOUNT ON
            DECLARE @objid int, @dbname sysname, @SyscomText nvarchar(max), @Line nvarchar(max), @LineId int
            CREATE TABLE #CommentText (LineId int, Text nvarchar(max) collate database_default)
            SELECT @dbname = PARSENAME(@objname, 3)
            IF @dbname IS NULL SELECT @dbname = DB_NAME()
            SELECT @objid = OBJECT_ID(@objname)
            IF (@objid IS NULL)
            BEGIN
                RAISERROR(15009, -1, -1, @objname, @dbname)
                RETURN (1)
            END
            IF ((SELECT 'count' = COUNT(*) FROM syscomments c, sysobjects o WHERE o.xtype NOT IN ('S', 'U') AND o.id = c.id AND o.id = @objid) = 0)
            BEGIN
                RAISERROR(15197, -1, -1, @objname)
                RETURN (1)
            END
            DECLARE ms_crs_syscom CURSOR LOCAL
            FOR SELECT text FROM syscomments WHERE id = @objid AND encrypted = 0
                ORDER BY number, colid
            FOR READ ONLY
            SELECT @LineId = 1
            OPEN ms_crs_syscom
            FETCH NEXT FROM ms_crs_syscom INTO @SyscomText
            WHILE @@FETCH_STATUS >= 0
            BEGIN
                INSERT #CommentText VALUES (@LineId, @SyscomText)
                SELECT @LineId = @LineId + 1
                FETCH NEXT FROM ms_crs_syscom INTO @SyscomText
            END
            CLOSE ms_crs_syscom
            DEALLOCATE ms_crs_syscom
            SELECT Text FROM #CommentText ORDER BY LineId
            DROP TABLE #CommentText
            RETURN (0)
            "#,
        )
        .unwrap();

        let out = sess
            .execute_batch("EXEC dbo.sp_helptext_2 'dbo.usp_Demo';")
            .unwrap();
        let rs = out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .expect("sp_helptext_2 resultset");
        assert_eq!(rs.rows.len(), 1);
        assert!(
            rs.rows[0][0].to_display_string().contains("usp_Demo"),
            "unexpected definition: {:?}",
            rs.rows[0][0]
        );

        let err = sess
            .execute_batch("EXEC dbo.sp_helptext_2 'dbo.MissingProc';")
            .unwrap_err();
        assert_eq!(err.number, 15009);
        assert_eq!(err.severity, 16);
        assert_eq!(err.state, 1);
    }

    #[test]
    fn v052_update_var_assignment_begin_tran_proc_go_alias_and_qualified_wildcard() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE DATABASE VisaTest; USE VisaTest;").unwrap();
        sess.execute_batch(
            "CREATE TABLE dbo.Vize (Id INT PRIMARY KEY, Statu INT); INSERT INTO dbo.Vize VALUES (1, 2);",
        )
        .unwrap();

        // SP starting with BEGIN TRANSACTION + mixed column & @var assignment in UPDATE
        sess.execute_batch(
            r#"
            CREATE PROCEDURE dbo.spUpdateAndSelect @id INT
            AS
            BEGIN TRANSACTION
                DECLARE @hit BIT = 0;
                UPDATE dbo.Vize SET Statu = 3, @hit = 1 WHERE Id = @id;
                SELECT v.*, @hit AS HitFlag FROM dbo.Vize v WHERE v.Id = @id;
            COMMIT TRANSACTION
            "#,
        )
        .unwrap();

        let hit_out = sess.execute_batch("EXEC dbo.spUpdateAndSelect 1;").unwrap();
        let hit_rs = hit_out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(hit_rs.rows[0][1], SqlValue::Int(3));
        assert_eq!(hit_rs.rows[0][2], SqlValue::Bit(true));

        // Ensure @var is NOT mutated when UPDATE matches 0 rows
        let miss_out = sess
            .execute_batch(
                "DECLARE @miss BIT = 0; UPDATE dbo.Vize SET Statu = 9, @miss = 1 WHERE Id = 999; SELECT @miss AS MissFlag;",
            )
            .unwrap();
        let miss_rs = miss_out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(miss_rs.rows[0][0], SqlValue::Bit(false));

        // `go` used as a table alias in JOIN
        let go_out = sess
            .execute_batch(
                "SELECT v.Id, go.Statu FROM dbo.Vize v LEFT JOIN dbo.Vize go ON go.Id = v.Id;",
            )
            .unwrap();
        let go_rs = go_out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(go_rs.rows.len(), 1);
        assert_eq!(go_rs.rows[0][1], SqlValue::Int(3));
    }

    #[test]
    fn v053_visametric_module_compat_fixes() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE DATABASE VisaCompat; USE VisaCompat;")
            .unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        // 1. Batch/module variable hoisting across skipped IF branch
        sess.execute_batch(
            r#"
            CREATE PROCEDURE dbo.spHoist @run BIT
            AS
            BEGIN
                IF @run = 1
                BEGIN
                    DECLARE @sigorta INT = 42;
                END
                SELECT COALESCE(@sigorta, 0) AS Sigorta;
            END
            "#,
        )
        .unwrap();
        let rs = first_rs(
            sess.execute_batch(
                "IF 1 = 0 BEGIN DECLARE @b INT = 9; END; SELECT @b; EXEC dbo.spHoist 0;",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0], SqlValue::Null);
        let outs = sess.execute_batch("EXEC dbo.spHoist 0;").unwrap();
        assert_eq!(first_rs(outs).rows[0][0], SqlValue::Int(0));
        let outs = sess.execute_batch("EXEC dbo.spHoist 1;").unwrap();
        assert_eq!(first_rs(outs).rows[0][0], SqlValue::Int(42));

        // 2. CREATE CLUSTERED INDEX & DROP INDEX on #temp tables
        let rs = first_rs(
            sess.execute_batch(
                "CREATE TABLE #states (statu INT, label NVARCHAR(20));
                 CREATE CLUSTERED INDEX IX_states ON #states (statu);
                 INSERT INTO #states VALUES (3, N'Basvuru');
                 SELECT label FROM #states WHERE statu = 3;
                 DROP INDEX IX_states ON #states;",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0], SqlValue::String("Basvuru".into()));

        // 3. Date day-offset (0 -> 1900-01-01), DateTime +/- days, DATETIMEOFFSET in DATE/EOMONTH, & ISDATE parity
        let rs = first_rs(
            sess.execute_batch(
                "SELECT
                    DATEADD(mm, DATEDIFF(m, 0, CAST('2026-10-13 15:00:00' AS DATETIME)), 0) AS MonthStart,
                    CONVERT(DATE, CAST('2026-10-13 23:21:27.788' AS DATETIME) - 1) AS Yesterday,
                    CAST('2026-10-13 23:21:27.788 +03:00' AS DATE) AS DtoDate,
                    EOMONTH('2026-10-13 23:21:27.788 +03:00') AS DtoEom,
                    ISDATE('0') AS IsDateZero,
                    ISDATE('') AS IsDateEmpty;",
            )
            .unwrap(),
        );
        assert!(matches!(&rs.rows[0][0], SqlValue::DateTime2(dt) if dt.date().to_string() == "2026-10-01"));
        assert_eq!(rs.rows[0][1].to_display_string(), "2026-10-12");
        assert_eq!(rs.rows[0][2].to_display_string(), "2026-10-13");
        assert_eq!(rs.rows[0][3].to_display_string(), "2026-10-31");
        assert_eq!(rs.rows[0][4], SqlValue::Int(0));
        assert_eq!(rs.rows[0][5], SqlValue::Int(0));

        // 4. Empty string coercion to 0/false for int/bigint/bit/float & variable assignment
        let rs = first_rs(
            sess.execute_batch(
                "DECLARE @n BIGINT = '';
                 SELECT CAST('' AS INT), CAST('' AS BIGINT), CAST('' AS BIT), CAST('' AS FLOAT), @n;",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0], SqlValue::Int(0));
        assert_eq!(rs.rows[0][1], SqlValue::BigInt(0));
        assert_eq!(rs.rows[0][2], SqlValue::Bit(false));
        assert_eq!(rs.rows[0][3], SqlValue::Float(0.0));
        assert_eq!(rs.rows[0][4], SqlValue::BigInt(0));

        // 5. Planner table cast targets (Date / DateTime / UniqueIdentifier)
        sess.execute_batch(
            "CREATE TABLE dbo.LogTbl (Id UNIQUEIDENTIFIER PRIMARY KEY, Tarih DATETIME2, OkBit BIT);
             INSERT INTO dbo.LogTbl VALUES ('11111111-2222-3333-4444-555555555555', '2026-10-13 14:22:33.123', 1);",
        )
        .unwrap();
        let rs = first_rs(
            sess.execute_batch(
                "SELECT CONVERT(DATE, Tarih), CAST(Id AS NVARCHAR(36)) FROM dbo.LogTbl;",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0].to_display_string(), "2026-10-13");
        assert_eq!(
            rs.rows[0][1],
            SqlValue::String("11111111-2222-3333-4444-555555555555".to_uppercase())
        );

        // 6. FOR JSON scalar subquery (multi-col, BIT->bool, nested path, NULL omitted, 0 rows -> NULL)
        let rs = first_rs(
            sess.execute_batch(
                "DECLARE @a INT = 7, @ok BIT = 1, @miss NVARCHAR(10) = NULL;
                 SELECT
                    (SELECT @a AS Num, @ok AS Ok, @miss AS Miss FOR JSON PATH, WITHOUT_ARRAY_WRAPPER) AS JsonObj,
                    (SELECT TOP 0 @a AS Num FOR JSON PATH, WITHOUT_ARRAY_WRAPPER) AS EmptyJson;",
            )
            .unwrap(),
        );
        let j_str = rs.rows[0][0].to_display_string();
        assert!(j_str.contains("\"Num\":7"), "got {j_str}");
        assert!(j_str.contains("\"Ok\":true"), "got {j_str}");
        assert!(!j_str.contains("Miss"), "got {j_str}");
        assert_eq!(rs.rows[0][1], SqlValue::Null);

        // 7. ORDER BY unique SELECT-list column when aliased away in joined tables
        sess.execute_batch(
            "CREATE TABLE dbo.T1 (Id INT, Tanim NVARCHAR(20));
             CREATE TABLE dbo.T2 (Id INT, Tanim NVARCHAR(20));
             INSERT INTO dbo.T1 VALUES (1, N'B'), (2, N'A');
             INSERT INTO dbo.T2 VALUES (1, N'X'), (2, N'Y');",
        )
        .unwrap();
        let rs = first_rs(
            sess.execute_batch(
                "SELECT t1.*, t2.Tanim AS BasvuruTipi FROM dbo.T1 t1 LEFT JOIN dbo.T2 t2 ON t2.Id = t1.Id ORDER BY Tanim;",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][1], SqlValue::String("A".into()));
        assert_eq!(rs.rows[1][1], SqlValue::String("B".into()));

        // 8. Stored procedure with EXECUTE AS CALLER inside body
        sess.execute_batch(
            "CREATE PROCEDURE dbo.spDiag AS BEGIN EXECUTE AS CALLER; SELECT 99 AS Val; END",
        )
        .unwrap();
        let rs = first_rs(sess.execute_batch("EXEC dbo.spDiag;").unwrap());
        assert_eq!(rs.rows[0][0], SqlValue::Int(99));
    }

    #[test]
    fn v054_procedural_scalar_udf_xp_regread_and_select_assign_accum() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE DATABASE VisaUdf; USE VisaUdf;")
            .unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        // 1. fnGetDateDueTimeZone pattern: table lookup + xp_regread + AT TIME ZONE + IF/RETURN
        sess.execute_batch(
            "CREATE TABLE dbo.Ulke (Id INT PRIMARY KEY, UlkeInfoCode NVARCHAR(10), TimeZoneInfo NVARCHAR(100), IsDefault BIT);
             INSERT INTO dbo.Ulke VALUES (1, N'RUS', N'Turkey Standard Time', 1), (2, N'KAZ', N'Central Asia Standard Time', 0);
             CREATE TABLE dbo.ListeFilters (Id INT IDENTITY(1,1) PRIMARY KEY, UserName NVARCHAR(100), RequestDate DATETIME NOT NULL);",
        )
        .unwrap();
        sess.execute_batch(
            r#"
            CREATE FUNCTION [dbo].[fnGetDateDueTimeZone]()
            RETURNS DATETIME
            AS
            BEGIN
                DECLARE @UlkeTimeZoneInfo NVARCHAR(MAX), @UlkeInfoKod NVARCHAR(10);
                SELECT @UlkeTimeZoneInfo = TimeZoneInfo, @UlkeInfoKod = UlkeInfoCode FROM Ulke WHERE IsDefault = 1;
                DECLARE @SystemTimeZone VARCHAR(50);
                EXEC MASTER.dbo.xp_regread 'HKEY_LOCAL_MACHINE', 'SYSTEM\CurrentControlSet\Control\TimeZoneInformation', 'TimeZoneKeyName', @SystemTimeZone OUT;
                DECLARE @GetDateDueTimeZone1 DATETIME, @GetDateDueTimeZone2 DATETIME;
                SELECT @GetDateDueTimeZone1 = CONVERT(DATETIME, GETDATE() AT TIME ZONE (SELECT @SystemTimeZone) AT TIME ZONE @UlkeTimeZoneInfo);
                IF (@UlkeInfoKod = 'IR')
                BEGIN
                    SET @GetDateDueTimeZone2 = CAST(SWITCHOFFSET(@GetDateDueTimeZone1, '-01:00') AS DATETIME);
                    RETURN @GetDateDueTimeZone2;
                END
                RETURN @GetDateDueTimeZone1;
            END
            "#,
        )
        .unwrap();
        sess.execute_batch(
            r#"
            CREATE PROCEDURE [dbo].[spSaveListeFiltersDefault] @u NVARCHAR(100)
            AS
            BEGIN
                DECLARE @GETDATE DATETIME;
                SELECT @GETDATE = dbo.fnGetDateDueTimeZone();
                INSERT INTO ListeFilters (UserName, RequestDate) VALUES (@u, @GETDATE);
            END
            "#,
        )
        .unwrap();

        let tz_rs = first_rs(
            sess.execute_batch("SELECT dbo.fnGetDateDueTimeZone() AS TzNow;")
                .unwrap(),
        );
        assert!(
            matches!(&tz_rs.rows[0][0], SqlValue::DateTime2(_)),
            "expected non-NULL DateTime2, got {:?}",
            tz_rs.rows[0][0]
        );

        sess.execute_batch("EXEC dbo.spSaveListeFiltersDefault N'test@kuika.com';")
            .unwrap();
        // Also test direct inline INSERT VALUES (dbo.fnGetDateDueTimeZone()) + uncommitted tx visibility
        sess.execute_batch(
            "BEGIN TRAN;
             UPDATE dbo.Ulke SET UlkeInfoCode = N'IR' WHERE Id = 1;
             INSERT INTO dbo.ListeFilters (UserName, RequestDate) VALUES (N'inline@kuika.com', dbo.fnGetDateDueTimeZone());
             ROLLBACK;",
        )
        .unwrap();
        let saved_rs = first_rs(
            sess.execute_batch("SELECT UserName, RequestDate FROM dbo.ListeFilters;")
                .unwrap(),
        );
        assert_eq!(saved_rs.rows.len(), 1);
        assert!(matches!(&saved_rs.rows[0][1], SqlValue::DateTime2(_)));

        // 2. Nested procedural scalar UDF + multi-row query calling procedural scalar UDF
        sess.execute_batch(
            r#"
            CREATE FUNCTION dbo.fnDouble(@x INT) RETURNS INT AS
            BEGIN
                IF @x IS NULL RETURN 0;
                RETURN @x * 2;
            END
            "#,
        )
        .unwrap();
        sess.execute_batch(
            r#"
            CREATE FUNCTION dbo.fnLabel(@lang NVARCHAR(2), @code INT) RETURNS NVARCHAR(50) AS
            BEGIN
                DECLARE @d INT = dbo.fnDouble(@code);
                IF @lang = 'TR'
                    RETURN CONCAT(N'Kod-', @d);
                RETURN CONCAT(N'Code-', @d);
            END
            "#,
        )
        .unwrap();
        let lbl_rs = first_rs(
            sess.execute_batch(
                "SELECT dbo.fnLabel('TR', Id), dbo.fnLabel('EN', Id) FROM dbo.Ulke ORDER BY Id;",
            )
            .unwrap(),
        );
        assert_eq!(lbl_rs.rows[0][0], SqlValue::String("Kod-2".into()));
        assert_eq!(lbl_rs.rows[1][1], SqlValue::String("Code-4".into()));

        // 3. WHILE loop scalar UDF (`fnSplitStringAndMask` pattern)
        sess.execute_batch(
            r#"
            CREATE FUNCTION dbo.fnSumUpTo(@n INT) RETURNS INT AS
            BEGIN
                DECLARE @i INT = 1, @acc INT = 0;
                WHILE @i <= @n
                BEGIN
                    SET @acc = @acc + @i;
                    SET @i = @i + 1;
                END
                RETURN @acc;
            END
            "#,
        )
        .unwrap();
        let sum_rs = first_rs(sess.execute_batch("SELECT dbo.fnSumUpTo(5);").unwrap());
        assert_eq!(sum_rs.rows[0][0], SqlValue::Int(15));

        // 4. Row-by-row self-referencing SELECT @s = COALESCE(@s + ',', '') + col FROM tbl (`fnCombineString` pattern)
        sess.execute_batch(
            "CREATE TABLE dbo.Tags (Id INT PRIMARY KEY, Tanim NVARCHAR(20));
             INSERT INTO dbo.Tags VALUES (1, N'A'), (2, N'B'), (3, N'C');",
        )
        .unwrap();
        let accum_rs = first_rs(
            sess.execute_batch(
                "DECLARE @s NVARCHAR(MAX);
                 SELECT @s = COALESCE(@s + ',', '') + Tanim FROM dbo.Tags ORDER BY Id;
                 SELECT @s;",
            )
            .unwrap(),
        );
        assert_eq!(accum_rs.rows[0][0], SqlValue::String("A,B,C".into()));
    }

    #[test]
    fn v055_correlated_subquery_and_apply_mstvf() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE DATABASE VisaMstvf; USE VisaMstvf;")
            .unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        sess.execute_batch(
            "CREATE TABLE dbo.FeeConfig (Code NVARCHAR(20) PRIMARY KEY, Rate DECIMAL(18, 2));
             INSERT INTO dbo.FeeConfig VALUES (N'VISA', 80.50), (N'VIP', 150.25);
             CREATE TABLE dbo.Apps (
                 Id INT PRIMARY KEY,
                 Code NVARCHAR(20),
                 Qty INT,
                 RefGuid UNIQUEIDENTIFIER
             );
             INSERT INTO dbo.Apps VALUES
                 (1, N'VISA', 2, '11111111-2222-3333-4444-555555555555'),
                 (2, N'VIP', 1, 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee'),
                 (3, N'NONE', 1, NULL);",
        )
        .unwrap();

        sess.execute_batch(
            r#"
            CREATE FUNCTION dbo.fnApplyRate(@val DECIMAL(18,2), @qty INT) RETURNS DECIMAL(18,2) AS
            BEGIN
                IF @val IS NULL OR @qty IS NULL RETURN 0;
                RETURN @val * @qty;
            END
            "#,
        )
        .unwrap();

        sess.execute_batch(
            r#"
            CREATE FUNCTION dbo.fnCalcFee(@code NVARCHAR(20), @qty INT, @tag UNIQUEIDENTIFIER)
            RETURNS @ret TABLE (
                Total DECIMAL(18, 2),
                CodeOut NVARCHAR(20),
                IsValid BIT,
                TagOut UNIQUEIDENTIFIER
            )
            AS
            BEGIN
                DECLARE @r DECIMAL(18, 2);
                SELECT TOP 1 @r = Rate FROM dbo.FeeConfig WHERE Code = @code;
                IF @r IS NOT NULL
                BEGIN
                    INSERT INTO @ret
                    SELECT dbo.fnApplyRate(@r, @qty), @code, 1, @tag;
                END
                RETURN;
            END
            "#,
        )
        .unwrap();

        let direct_scalar = first_rs(sess.execute_batch("SELECT dbo.fnApplyRate(80.50, 2);").unwrap());
        assert_eq!(direct_scalar.rows[0][0].to_display_string(), "161.00");

        // 1. Correlated MSTVF inside scalar subquery and CASE WHEN
        let subq_rs = first_rs(
            sess.execute_batch(
                "SELECT a.Id,
                        CASE WHEN a.Code = N'NONE' THEN 0
                             ELSE COALESCE((SELECT TOP 1 Total FROM dbo.fnCalcFee(a.Code, a.Qty, a.RefGuid)), 0)
                        END AS Fee,
                        (SELECT TOP 1 TagOut FROM dbo.fnCalcFee(a.Code, a.Qty, a.RefGuid)) AS TagOut
                 FROM dbo.Apps a
                 ORDER BY a.Id;",
            )
            .unwrap(),
        );
        assert_eq!(subq_rs.rows[0][1].to_display_string(), "161.00");
        assert_eq!(
            subq_rs.rows[0][2],
            SqlValue::Guid(pockettsql_types::parse_guid_str("11111111-2222-3333-4444-555555555555").unwrap())
        );
        assert_eq!(subq_rs.rows[1][1].to_display_string(), "150.25");
        assert_eq!(subq_rs.rows[2][1].to_display_string(), "0.00");
        assert_eq!(subq_rs.rows[2][2], SqlValue::Null);

        // 2. CROSS APPLY & OUTER APPLY with correlated MSTVF arguments
        let cross_rs = first_rs(
            sess.execute_batch(
                "SELECT a.Id, f.Total, f.CodeOut, f.IsValid
                 FROM dbo.Apps a
                 CROSS APPLY dbo.fnCalcFee(a.Code, a.Qty, a.RefGuid) f
                 ORDER BY a.Id;",
            )
            .unwrap(),
        );
        assert_eq!(cross_rs.rows.len(), 2);
        assert_eq!(cross_rs.rows[0][1].to_display_string(), "161.00");
        assert_eq!(cross_rs.rows[0][3], SqlValue::Bit(true));

        let outer_rs = first_rs(
            sess.execute_batch(
                "SELECT a.Id, f.Total
                 FROM dbo.Apps a
                 OUTER APPLY dbo.fnCalcFee(a.Code, a.Qty, a.RefGuid) f
                 ORDER BY a.Id;",
            )
            .unwrap(),
        );
        assert_eq!(outer_rs.rows.len(), 3);
        assert_eq!(outer_rs.rows[2][1], SqlValue::Null);
    }

    #[test]
    fn v056_case_coalesce_iif_bit_and_money_type_preservation() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        let rs = first_rs(
            sess.execute_batch(
                "SELECT
                    CASE WHEN 1 = 1 THEN CAST(1 AS bit) ELSE CAST(0 AS bit) END AS b_case,
                    IIF(1 = 1, CAST(1 AS bit), CAST(0 AS bit)) AS b_iif,
                    COALESCE(CAST(NULL AS bit), CAST(1 AS bit)) AS b_coal,
                    CASE WHEN 1 = 1 THEN 0 ELSE CAST(12.50 AS decimal(18,2)) END AS dec_mixed,
                    CASE WHEN 1 = 1 THEN CAST(10 AS money) ELSE 0 END AS mon_mixed;",
            )
            .unwrap(),
        );

        assert_eq!(rs.columns[0].sql_type, pockettsql_types::SqlType::Bit);
        assert_eq!(rs.rows[0][0], SqlValue::Bit(true));
        assert_eq!(rs.columns[1].sql_type, pockettsql_types::SqlType::Bit);
        assert_eq!(rs.rows[0][1], SqlValue::Bit(true));
        assert_eq!(rs.columns[2].sql_type, pockettsql_types::SqlType::Bit);
        assert_eq!(rs.rows[0][2], SqlValue::Bit(true));
        assert!(matches!(
            rs.columns[3].sql_type,
            pockettsql_types::SqlType::Decimal { .. }
        ));
        assert_eq!(rs.rows[0][3].to_display_string(), "0.00");
        assert_eq!(rs.columns[4].sql_type, pockettsql_types::SqlType::Money);
        assert_eq!(rs.rows[0][4].to_display_string(), "10.0000");

        let rs2 = first_rs(
            sess.execute_batch(
                "SELECT CASE WHEN 1 = 0 THEN 0 ELSE CAST(12.50 AS decimal(18,2)) END AS dec_else;",
            )
            .unwrap(),
        );
        assert!(matches!(
            rs2.columns[0].sql_type,
            pockettsql_types::SqlType::Decimal { .. }
        ));
        assert_eq!(rs2.rows[0][0].to_display_string(), "12.50");
    }

    #[test]
    fn v057_non_pk_identity_proc_temps_update_corr_collation_dmvs() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE DATABASE VisaV057; USE VisaV057;")
            .unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        // 1. Non-PK BIGINT IDENTITY(1,1) on UNIQUEIDENTIFIER PK table + VALUES / SELECT / SCOPE_IDENTITY
        sess.execute_batch(
            "CREATE TABLE dbo.VizeDoc (
                Id UNIQUEIDENTIFIER NOT NULL PRIMARY KEY,
                Barkod BIGINT IDENTITY(1,1) NOT NULL,
                Ad NVARCHAR(50) NOT NULL
             );
             CREATE TABLE dbo.PaketDoc (
                PaketId UNIQUEIDENTIFIER NOT NULL,
                VizeId UNIQUEIDENTIFIER NOT NULL
             );",
        )
        .unwrap();

        let r_id = first_rs(
            sess.execute_batch(
                "INSERT INTO dbo.VizeDoc (Id, Ad) VALUES ('11111111-1111-1111-1111-111111111111', N'Ali');
                 DECLARE @s1 BIGINT = SCOPE_IDENTITY();
                 INSERT INTO dbo.VizeDoc (Id, Ad)
                 SELECT '22222222-2222-2222-2222-222222222222', N'Veli'
                 UNION ALL
                 SELECT '33333333-3333-3333-3333-333333333333', N'Can';
                 DECLARE @s2 BIGINT = SCOPE_IDENTITY();
                 SELECT @s1 AS S1, @s2 AS S2, COUNT(*) AS Cnt, MAX(Barkod) AS MaxB FROM dbo.VizeDoc;",
            )
            .unwrap(),
        );
        assert_eq!(r_id.rows[0][0], SqlValue::BigInt(1));
        assert_eq!(r_id.rows[0][1], SqlValue::BigInt(3));
        assert_eq!(r_id.rows[0][2], SqlValue::Int(3));
        assert_eq!(r_id.rows[0][3], SqlValue::BigInt(3));

        // 2. Proc-local #temp cleanup without dropping caller #outer_temp
        sess.execute_batch(
            "CREATE PROCEDURE dbo.spLocalTempTest @x INT AS
             BEGIN
                 CREATE TABLE #local_t (v INT);
                 INSERT INTO #local_t VALUES (@x);
                 SELECT v FROM #local_t;
             END;",
        )
        .unwrap();
        let rt1 = first_rs(
            sess.execute_batch(
                "CREATE TABLE #outer_t (k INT);
                 INSERT INTO #outer_t VALUES (99);
                 EXEC dbo.spLocalTempTest @x = 7;",
            )
            .unwrap(),
        );
        assert_eq!(rt1.rows[0][0], SqlValue::Int(7));
        let rt2 = first_rs(
            sess.execute_batch(
                "EXEC dbo.spLocalTempTest @x = 8;
                 SELECT k FROM #outer_t;",
            )
            .unwrap(),
        );
        assert_eq!(rt2.rows[0][0], SqlValue::Int(8));
        // Second result set has #outer_t
        let outer_outs = sess.execute_batch("SELECT k FROM #outer_t;").unwrap();
        assert_eq!(first_rs(outer_outs).rows[0][0], SqlValue::Int(99));

        // 3. Single-table UPDATE & DELETE correlated subqueries referencing TableName.Col
        sess.execute_batch(
            "INSERT INTO dbo.PaketDoc VALUES ('aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', '22222222-2222-2222-2222-222222222222');
             UPDATE dbo.VizeDoc SET Ad = N'VeliUpdated'
             WHERE EXISTS (SELECT 1 FROM dbo.PaketDoc pd WHERE pd.VizeId = VizeDoc.Id);
             DELETE FROM dbo.VizeDoc
             WHERE EXISTS (SELECT 1 FROM dbo.PaketDoc pd WHERE pd.VizeId = VizeDoc.Id AND VizeDoc.Barkod = 999);",
        )
        .unwrap();
        let upd_rs = first_rs(
            sess.execute_batch(
                "SELECT Ad FROM dbo.VizeDoc WHERE Id = '22222222-2222-2222-2222-222222222222';",
            )
            .unwrap(),
        );
        assert_eq!(upd_rs.rows[0][0].to_display_string(), "VeliUpdated");

        // 4. Latin1_General_BIN LIKE character-class check & CP1254
        let bin_rs = first_rs(
            sess.execute_batch(
                "SELECT
                    CASE WHEN N'ABC123' LIKE '%[^a-zA-Z0-9]%' COLLATE Latin1_General_BIN THEN 1 ELSE 0 END AS bad_ascii,
                    CASE WHEN N'ABC_123' LIKE '%[^a-zA-Z0-9]%' COLLATE Latin1_General_BIN THEN 1 ELSE 0 END AS bad_under,
                    CASE WHEN N'ÖABC' LIKE '%[^a-zA-Z0-9]%' COLLATE Latin1_General_BIN THEN 1 ELSE 0 END AS bad_umlaut,
                    CASE WHEN N'İstanbul' COLLATE SQL_Latin1_General_Cp1254_CI_AS = N'istanbul' COLLATE SQL_Latin1_General_Cp1254_CI_AS THEN 1 ELSE 0 END AS tr_eq;",
            )
            .unwrap(),
        );
        assert_eq!(bin_rs.rows[0][0], SqlValue::Int(0));
        assert_eq!(bin_rs.rows[0][1], SqlValue::Int(1));
        assert_eq!(bin_rs.rows[0][2], SqlValue::Int(1));
        assert_eq!(bin_rs.rows[0][3], SqlValue::Int(1));

        // 5. DATEPART / DATEADD MILLISECOND & WEEK
        let dt_rs = first_rs(
            sess.execute_batch(
                "DECLARE @dt DATETIME = '2026-04-14 10:20:30.456';
                 SELECT DATEPART(MILLISECOND, @dt) AS ms,
                        DATEPART(MILLISECOND, DATEADD(MILLISECOND, -DATEPART(MILLISECOND, @dt), @dt)) AS zeroed,
                        DATEPART(WEEK, @dt) AS wk;",
            )
            .unwrap(),
        );
        assert_eq!(dt_rs.rows[0][0], SqlValue::Int(456));
        assert_eq!(dt_rs.rows[0][1], SqlValue::Int(0));
        assert_eq!(dt_rs.rows[0][2], SqlValue::Int(16));

        // 6. sys.sysprocesses / sys.dm_exec_connections joined on @@SPID, sys.foreign_keys.schema_id,
        // sys.procedures.is_ms_shipped, DATABASE_PRINCIPAL_ID(), dm_db_index_physical_stats, CHECKPOINT
        let dmv_rs = first_rs(
            sess.execute_batch(
                "CHECKPOINT;
                 SELECT
                    (SELECT TOP 1 RTRIM(s.hostname) FROM sys.sysprocesses s JOIN sys.dm_exec_connections dc ON s.spid = dc.session_id WHERE s.spid = @@SPID) AS hn,
                    (SELECT TOP 1 dc.client_net_address FROM sys.dm_exec_connections dc WHERE dc.session_id = @@SPID) AS ip,
                    (SELECT COUNT(*) FROM sys.foreign_keys fk WHERE fk.schema_id = 1) AS fk_cnt,
                    (SELECT COUNT(*) FROM sys.procedures pr WHERE pr.is_ms_shipped = 0) AS proc_cnt,
                    DATABASE_PRINCIPAL_ID() AS dp_id,
                    (SELECT COUNT(*) FROM sys.dm_db_index_physical_stats(DB_ID(), NULL, NULL, NULL, NULL)) AS ips_cnt;",
            )
            .unwrap(),
        );
        assert_eq!(dmv_rs.rows[0][0].to_display_string(), "pockettsql-client");
        assert_eq!(dmv_rs.rows[0][1].to_display_string(), "127.0.0.1");
        assert_eq!(dmv_rs.rows[0][2], SqlValue::Int(0));
        assert!(dmv_rs.rows[0][3].as_i64().unwrap().unwrap_or(0) >= 1);
        assert_eq!(dmv_rs.rows[0][4], SqlValue::Int(1));
        assert_eq!(dmv_rs.rows[0][5], SqlValue::Int(0));
    }

    #[test]
    fn v058_convert_date_styles_104_103_105_101_112() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        let rs = first_rs(
            sess.execute_batch(
                "SELECT
                    CONVERT(DATE, '14.04.2026', 104) AS d104,
                    CONVERT(DATETIME, '14.04.2026 15:30:00', 104) AS dt104,
                    CONVERT(DATE, '14/04/2026', 103) AS d103,
                    CONVERT(DATE, '14-04-2026', 105) AS d105,
                    CONVERT(DATE, '04/14/2026', 101) AS d101,
                    CONVERT(DATE, '20260414', 112) AS d112;",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0].to_display_string(), "2026-04-14");
        assert!(rs.rows[0][1].to_display_string().starts_with("2026-04-14 15:30:00"));
        assert_eq!(rs.rows[0][2].to_display_string(), "2026-04-14");
        assert_eq!(rs.rows[0][3].to_display_string(), "2026-04-14");
        assert_eq!(rs.rows[0][4].to_display_string(), "2026-04-14");
        assert_eq!(rs.rows[0][5].to_display_string(), "2026-04-14");
    }

    #[test]
    fn v059_cast_convert_bare_varchar_default_len_30() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        let rs = first_rs(
            sess.execute_batch(
                "CREATE TABLE dbo.V059Ddl (v VARCHAR NOT NULL);
                 SELECT
                    CAST(2026 AS VARCHAR) AS c_vc,
                    CAST(N'1234567890' AS NVARCHAR) AS c_nvc,
                    CONVERT(VARCHAR, 2026) AS cv_vc,
                    COL_LENGTH('dbo.V059Ddl', 'v') AS ddl_vc1,
                    CONVERT(DATE, RIGHT('0' + CAST(14 AS VARCHAR), 2) + '.' + RIGHT('0' + CAST(4 AS VARCHAR), 2) + '.' + CAST(2026 AS VARCHAR), 104) AS parsed_104;",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0].to_display_string(), "2026");
        assert_eq!(rs.rows[0][1].to_display_string(), "1234567890");
        assert_eq!(rs.rows[0][2].to_display_string(), "2026");
        assert_eq!(rs.rows[0][3], SqlValue::SmallInt(1));
        assert_eq!(rs.rows[0][4].to_display_string(), "2026-04-14");
    }

    #[test]
    fn v060_cbo_planner_guid_date_numeric_string_comparisons() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        sess.execute_batch(
            "CREATE TABLE dbo.LogTxV060 (
                Id UNIQUEIDENTIFIER NOT NULL PRIMARY KEY,
                VizeId UNIQUEIDENTIFIER NOT NULL,
                Dt DATETIME2 NOT NULL,
                D DATE NOT NULL,
                N INT NOT NULL,
                Amt DECIMAL(18,2) NOT NULL
            );
            CREATE INDEX IX_LogTxV060_Vize ON dbo.LogTxV060(VizeId);
            DECLARE @i INT = 1;
            WHILE @i <= 40
            BEGIN
                INSERT INTO dbo.LogTxV060 (Id, VizeId, Dt, D, N, Amt)
                VALUES (
                    NEWID(),
                    CASE WHEN @i <= 3 THEN '17F5D207-6A0B-41E7-85CE-D9D95618967B' ELSE 'AAAAAAAA-1111-2222-3333-444444444444' END,
                    CASE WHEN @i <= 3 THEN '2026-06-15T10:30:00' ELSE '2025-01-01T00:00:00' END,
                    CASE WHEN @i <= 3 THEN '2026-06-15' ELSE '2025-01-01' END,
                    @i,
                    CAST(@i AS DECIMAL(18,2)) + 0.50
                );
                SET @i += 1;
            END;",
        )
        .unwrap();

        let rs_top = first_rs(
            sess.execute_batch(
                "SELECT COUNT(*) FROM dbo.LogTxV060 WHERE VizeId = '17F5D207-6A0B-41E7-85CE-D9D95618967B';",
            )
            .unwrap(),
        );
        assert_eq!(rs_top.rows[0][0], SqlValue::Int(3));

        let rs_top_lower = first_rs(
            sess.execute_batch(
                "SELECT COUNT(*) FROM dbo.LogTxV060 WHERE VizeId = '17f5d207-6a0b-41e7-85ce-d9d95618967b';",
            )
            .unwrap(),
        );
        assert_eq!(rs_top_lower.rows[0][0], SqlValue::Int(3));

        let rs_top_in = first_rs(
            sess.execute_batch(
                "SELECT COUNT(*) FROM dbo.LogTxV060 WHERE VizeId IN ('17F5D207-6A0B-41E7-85CE-D9D95618967B', 'BBBBBBBB-1111-2222-3333-444444444444');",
            )
            .unwrap(),
        );
        assert_eq!(rs_top_in.rows[0][0], SqlValue::Int(3));

        let rs_top_dt = first_rs(
            sess.execute_batch(
                "SELECT COUNT(*) FROM dbo.LogTxV060 WHERE Dt >= '2026-01-01' AND D BETWEEN '2026-01-01' AND '2026-12-31';",
            )
            .unwrap(),
        );
        assert_eq!(rs_top_dt.rows[0][0], SqlValue::Int(3));

        let rs_top_num = first_rs(
            sess.execute_batch(
                "SELECT COUNT(*) FROM dbo.LogTxV060 WHERE N = '2' AND Amt = '2.50';",
            )
            .unwrap(),
        );
        assert_eq!(rs_top_num.rows[0][0], SqlValue::Int(1));

        let rs_top_case = first_rs(
            sess.execute_batch(
                "SELECT SUM(CASE VizeId WHEN '17F5D207-6A0B-41E7-85CE-D9D95618967B' THEN 1 ELSE 0 END) FROM dbo.LogTxV060;",
            )
            .unwrap(),
        );
        assert_eq!(rs_top_case.rows[0][0], SqlValue::Int(3));

        let rs = first_rs(
            sess.execute_batch(
                "SELECT
                    (SELECT COUNT(*) FROM dbo.LogTxV060 WHERE VizeId = '17F5D207-6A0B-41E7-85CE-D9D95618967B') AS cnt_upper,
                    (SELECT COUNT(*) FROM dbo.LogTxV060 WHERE VizeId = '17f5d207-6a0b-41e7-85ce-d9d95618967b') AS cnt_lower,
                    (SELECT COUNT(*) FROM dbo.LogTxV060 WHERE VizeId IN ('17F5D207-6A0B-41E7-85CE-D9D95618967B', 'BBBBBBBB-1111-2222-3333-444444444444')) AS cnt_in,
                    (SELECT COUNT(*) FROM dbo.LogTxV060 WHERE Dt >= '2026-01-01') AS cnt_dt,
                    (SELECT COUNT(*) FROM dbo.LogTxV060 WHERE D BETWEEN '2026-01-01' AND '2026-12-31') AS cnt_between,
                    (SELECT COUNT(*) FROM dbo.LogTxV060 WHERE N = '2') AS cnt_int_str,
                    (SELECT COUNT(*) FROM dbo.LogTxV060 WHERE Amt = '2.50') AS cnt_dec_str,
                    (SELECT SUM(CASE VizeId WHEN '17F5D207-6A0B-41E7-85CE-D9D95618967B' THEN 1 ELSE 0 END) FROM dbo.LogTxV060) AS cnt_case;",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0], SqlValue::Int(3));
        assert_eq!(rs.rows[0][1], SqlValue::Int(3));
        assert_eq!(rs.rows[0][2], SqlValue::Int(3));
        assert_eq!(rs.rows[0][3], SqlValue::Int(3));
        assert_eq!(rs.rows[0][4], SqlValue::Int(3));
        assert_eq!(rs.rows[0][5], SqlValue::Int(1));
        assert_eq!(rs.rows[0][6], SqlValue::Int(1));
        assert_eq!(rs.rows[0][7], SqlValue::Int(3));
    }

    #[test]
    fn v061_set_options_and_table_var_rollback_survival() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        sess.execute_batch("CREATE TABLE dbo.TSetV061 (id INT, note VARCHAR(50));")
            .unwrap();

        // 1. Default @@OPTIONS, @@DATEFIRST, @@LOCK_TIMEOUT, @@MICROSOFTVERSION
        let rs_def = first_rs(
            sess.execute_batch(
                "SELECT @@OPTIONS, @@DATEFIRST, @@LOCK_TIMEOUT, @@MICROSOFTVERSION, ROWCOUNT_BIG();",
            )
            .unwrap(),
        );
        assert_eq!(rs_def.rows[0][0], SqlValue::Int(5496));
        assert_eq!(rs_def.rows[0][1], SqlValue::TinyInt(7));
        assert_eq!(rs_def.rows[0][2], SqlValue::Int(-1));
        assert_eq!(rs_def.rows[0][3], SqlValue::Int(0x1000_03E8));
        assert_eq!(rs_def.rows[0][4], SqlValue::BigInt(0));

        // 2. IMPLICIT_TRANSACTIONS
        sess.execute_batch("SET IMPLICIT_TRANSACTIONS ON;").unwrap();
        let tc0 = first_rs(sess.execute_batch("SELECT @@TRANCOUNT;").unwrap());
        assert_eq!(tc0.rows[0][0], SqlValue::Int(0));
        sess.execute_batch("INSERT INTO dbo.TSetV061 VALUES (1, 'imp');")
            .unwrap();
        let tc1 = first_rs(sess.execute_batch("SELECT @@TRANCOUNT;").unwrap());
        assert_eq!(tc1.rows[0][0], SqlValue::Int(1));
        sess.execute_batch("ROLLBACK TRAN;").unwrap();
        let tc2 = first_rs(sess.execute_batch("SELECT @@TRANCOUNT;").unwrap());
        assert_eq!(tc2.rows[0][0], SqlValue::Int(0));
        let cnt_after_rb = first_rs(sess.execute_batch("SELECT COUNT(*) FROM dbo.TSetV061;").unwrap());
        assert_eq!(cnt_after_rb.rows[0][0], SqlValue::Int(0));
        sess.execute_batch("COMMIT TRAN;").unwrap(); // SELECT FROM above started implicit tx
        sess.execute_batch("SET IMPLICIT_TRANSACTIONS OFF;")
            .unwrap();

        // 3. ROWCOUNT limiting SELECT / UPDATE / DELETE + ROWCOUNT_BIG()
        sess.execute_batch(
            "INSERT INTO dbo.TSetV061 VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, NULL);",
        )
        .unwrap();
        sess.execute_batch("SET ROWCOUNT 2;").unwrap();
        let rs_rc = first_rs(
            sess.execute_batch("SELECT id FROM dbo.TSetV061 ORDER BY id;")
                .unwrap(),
        );
        assert_eq!(rs_rc.rows.len(), 2);
        let rs_rcbig = first_rs(sess.execute_batch("SELECT ROWCOUNT_BIG();").unwrap());
        assert_eq!(rs_rcbig.rows[0][0], SqlValue::BigInt(2));
        sess.execute_batch("UPDATE dbo.TSetV061 SET note = 'upd';")
            .unwrap();
        let rs_upd = first_rs(sess.execute_batch("SELECT ROWCOUNT_BIG();").unwrap());
        assert_eq!(rs_upd.rows[0][0], SqlValue::BigInt(2));
        sess.execute_batch("SET ROWCOUNT 0;").unwrap();

        // 4. DATEFIRST & DATEFORMAT
        sess.execute_batch("SET DATEFIRST 1; SET DATEFORMAT dmy;")
            .unwrap();
        let rs_dt = first_rs(
            sess.execute_batch(
                "SELECT @@DATEFIRST, DATEPART(weekday, '2026-12-14'), CAST('25/12/2026' AS DATE), ISDATE('25/12/2026'), ISDATE('13/25/2026');",
            )
            .unwrap(),
        );
        assert_eq!(rs_dt.rows[0][0], SqlValue::TinyInt(1));
        assert_eq!(rs_dt.rows[0][1], SqlValue::Int(1));
        assert_eq!(rs_dt.rows[0][2], SqlValue::Date(chrono::NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()));
        assert_eq!(rs_dt.rows[0][3], SqlValue::Int(1));
        assert_eq!(rs_dt.rows[0][4], SqlValue::Int(0));
        sess.execute_batch("SET DATEFIRST 7; SET DATEFORMAT mdy;")
            .unwrap();

        // 5. ANSI_NULLS OFF & CONCAT_NULL_YIELDS_NULL OFF & QUOTED_IDENTIFIER OFF
        sess.execute_batch("INSERT INTO dbo.TSetV061 VALUES (5, NULL);")
            .unwrap();
        sess.execute_batch("SET ANSI_NULLS OFF; SET CONCAT_NULL_YIELDS_NULL OFF; SET QUOTED_IDENTIFIER OFF;")
            .unwrap();
        let rs_ansi = first_rs(
            sess.execute_batch(
                "DECLARE @x VARCHAR(10) = NULL;
                 SELECT
                    CASE WHEN NULL = NULL THEN 1 ELSE 0 END,
                    (SELECT COUNT(*) FROM dbo.TSetV061 WHERE note = NULL),
                    (SELECT COUNT(*) FROM dbo.TSetV061 WHERE note = @x),
                    'abc' + NULL,
                    \"quoted_str\";",
            )
            .unwrap(),
        );
        assert_eq!(rs_ansi.rows[0][0], SqlValue::Int(1));
        assert_eq!(rs_ansi.rows[0][1], SqlValue::Int(2));
        assert_eq!(rs_ansi.rows[0][2], SqlValue::Int(2));
        assert_eq!(rs_ansi.rows[0][3], SqlValue::String("abc".into()));
        assert_eq!(rs_ansi.rows[0][4], SqlValue::String("quoted_str".into()));
        sess.execute_batch("SET ANSI_NULLS, QUOTED_IDENTIFIER ON; SET CONCAT_NULL_YIELDS_NULL ON;")
            .unwrap();

        // 6. ARITHABORT OFF + ANSI_WARNINGS OFF & ARITHIGNORE ON
        sess.execute_batch("SET ARITHABORT OFF; SET ANSI_WARNINGS OFF;")
            .unwrap();
        let rs_div = first_rs(
            sess.execute_batch(
                "SELECT 1 / 0, 1.0 / 0.0, CAST(10 AS DECIMAL(10,2)) / 0;",
            )
            .unwrap(),
        );
        assert_eq!(rs_div.rows[0][0], SqlValue::Null);
        assert_eq!(rs_div.rows[0][1], SqlValue::Null);
        assert_eq!(rs_div.rows[0][2], SqlValue::Null);
        sess.execute_batch("SET ARITHABORT ON; SET ANSI_WARNINGS ON;")
            .unwrap();

        // 7. PARSEONLY, CONTEXT_INFO, LOCK_TIMEOUT
        sess.execute_batch("SET LOCK_TIMEOUT 2500; SET CONTEXT_INFO 0xDEADBEEF;")
            .unwrap();
        let rs_ctx = first_rs(
            sess.execute_batch("SELECT @@LOCK_TIMEOUT, CONTEXT_INFO();")
                .unwrap(),
        );
        assert_eq!(rs_ctx.rows[0][0], SqlValue::Int(2500));
        assert_eq!(
            rs_ctx.rows[0][1],
            SqlValue::Binary(vec![0xDE, 0xAD, 0xBE, 0xEF])
        );

        sess.execute_batch("SET PARSEONLY ON;").unwrap();
        sess.execute_batch("INSERT INTO dbo.TSetV061 VALUES (999, 'skipped');")
            .unwrap();
        sess.execute_batch("SET PARSEONLY OFF;").unwrap();
        let rs_po = first_rs(
            sess.execute_batch("SELECT COUNT(*) FROM dbo.TSetV061 WHERE id = 999;")
                .unwrap(),
        );
        assert_eq!(rs_po.rows[0][0], SqlValue::Int(0));

        // 8. @table variable rollback survival vs permanent + #temp rollback
        let rs_tv = first_rs(
            sess.execute_batch(
                "DECLARE @tv TABLE (id INT, val VARCHAR(20));
                 INSERT INTO @tv VALUES (1, 'before');
                 CREATE TABLE #tmp (id INT);
                 INSERT INTO #tmp VALUES (1);
                 BEGIN TRAN;
                 INSERT INTO dbo.TSetV061 VALUES (888, 'rolled_back');
                 INSERT INTO #tmp VALUES (2);
                 INSERT INTO @tv VALUES (2, 'survived');
                 ROLLBACK TRAN;
                 SELECT
                    (SELECT COUNT(*) FROM @tv) AS tv_cnt,
                    (SELECT COUNT(*) FROM #tmp) AS tmp_cnt,
                    (SELECT COUNT(*) FROM dbo.TSetV061 WHERE id = 888) AS perm_cnt;",
            )
            .unwrap(),
        );
        assert_eq!(rs_tv.rows[0][0], SqlValue::Int(2));
        assert_eq!(rs_tv.rows[0][1], SqlValue::Int(1));
        assert_eq!(rs_tv.rows[0][2], SqlValue::Int(0));
    }

    #[test]
    fn v062_babelfish_builtin_functions() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        // 1. ERROR_PROCEDURE() top-level NULL vs stored procedure catch
        sess.execute_batch(
            "CREATE PROCEDURE dbo.usp_FailInnerV062 AS
             BEGIN
                RAISERROR('boom', 16, 1);
             END;",
        )
        .unwrap();
        let rs_ep = first_rs(
            sess.execute_batch(
                "DECLARE @top NVARCHAR(128), @inner NVARCHAR(128);
                 BEGIN TRY SELECT 1/0; END TRY BEGIN CATCH SET @top = ERROR_PROCEDURE(); END CATCH;
                 BEGIN TRY EXEC dbo.usp_FailInnerV062; END TRY BEGIN CATCH SET @inner = ERROR_PROCEDURE(); END CATCH;
                 SELECT @top, @inner;",
            )
            .unwrap(),
        );
        assert_eq!(rs_ep.rows[0][0], SqlValue::Null);
        assert_eq!(rs_ep.rows[0][1], SqlValue::String("usp_FailInnerV062".into()));

        // 2. IDENT_SEED / IDENT_INCR & TRIGGER_NESTLEVEL
        sess.execute_batch(
            "CREATE TABLE dbo.TIdV062 (id INT IDENTITY(100, 5) PRIMARY KEY, name VARCHAR(20));
             CREATE TABLE dbo.TLogV062 (nl INT, nl_after INT, nl_io INT, host VARCHAR(50));
             CREATE TRIGGER dbo.tr_v062 ON dbo.TIdV062 AFTER INSERT AS
             BEGIN
                INSERT INTO dbo.TLogV062
                SELECT TRIGGER_NESTLEVEL(),
                       TRIGGER_NESTLEVEL(OBJECT_ID('dbo.tr_v062'), 'AFTER', 'DML'),
                       TRIGGER_NESTLEVEL(OBJECT_ID('dbo.tr_v062'), 'INSTEAD OF', 'DML'),
                       HOST_ID();
             END;
             INSERT INTO dbo.TIdV062(name) VALUES ('Abc');",
        )
        .unwrap();
        let rs_trig = first_rs(
            sess.execute_batch(
                "SELECT nl, nl_after, nl_io, LEN(host),
                        TRIGGER_NESTLEVEL(),
                        IDENT_SEED('dbo.TIdV062'),
                        IDENT_INCR('dbo.TIdV062')
                 FROM dbo.TLogV062;",
            )
            .unwrap(),
        );
        assert_eq!(rs_trig.rows[0][0], SqlValue::Int(1));
        assert_eq!(rs_trig.rows[0][1], SqlValue::Int(1));
        assert_eq!(rs_trig.rows[0][2], SqlValue::Int(0));
        assert!(matches!(rs_trig.rows[0][3], SqlValue::Int(n) if n > 0));
        assert_eq!(rs_trig.rows[0][4], SqlValue::Int(0));
        assert_eq!(rs_trig.rows[0][5].to_display_string(), "100");
        assert_eq!(rs_trig.rows[0][6].to_display_string(), "5");

        // 3. STRING_ESCAPE, BINARY_CHECKSUM(*), fn_varbintohexstr/substring, ENCRYPT/DECRYPTBYPASSPHRASE, *PROPERTY
        let rs_fn = first_rs(
            sess.execute_batch(
                "DECLARE @enc VARBINARY(8000) = ENCRYPTBYPASSPHRASE('secret!', 'hello world', 1, 'auth1');
                 SELECT
                    STRING_ESCAPE('a\"b\\c\nd', 'json'),
                    STRING_ESCAPE('x', 'xml'),
                    CASE WHEN BINARY_CHECKSUM('Abc') <> BINARY_CHECKSUM('abc') THEN 1 ELSE 0 END,
                    CASE WHEN CHECKSUM('Abc') = CHECKSUM('abc') THEN 1 ELSE 0 END,
                    (SELECT BINARY_CHECKSUM(*) FROM dbo.TIdV062),
                    sys.fn_varbintohexstr(0xDEAD01),
                    sys.fn_varbintohexsubstring(0, 0xDEAD01, 2, 2),
                    CONVERT(VARCHAR(100), DECRYPTBYPASSPHRASE('secret!', @enc, 1, 'auth1')),
                    DECRYPTBYPASSPHRASE('wrong!', @enc, 1, 'auth1'),
                    DECRYPTBYPASSPHRASE('secret!', @enc, 1, 'wrong_auth'),
                    COLLATIONPROPERTY('SQL_Latin1_General_CP1_CI_AS', 'CodePage'),
                    COLLATIONPROPERTY('SQL_Latin1_General_CP1_CI_AS', 'LCID'),
                    TYPEPROPERTY('decimal', 'Precision'),
                    LOGINPROPERTY('sa', 'IsLocked'),
                    LOGINPROPERTY('nonexistent_login_xyz', 'IsLocked'),
                    ASSEMBLYPROPERTY('MyAsm', 'SimpleName');",
            )
            .unwrap(),
        );
        assert_eq!(rs_fn.rows[0][0], SqlValue::String("a\\\"b\\\\c\\nd".into()));
        assert_eq!(rs_fn.rows[0][1], SqlValue::Null);
        assert_eq!(rs_fn.rows[0][2], SqlValue::Int(1));
        assert_eq!(rs_fn.rows[0][3], SqlValue::Int(1));
        assert!(matches!(rs_fn.rows[0][4], SqlValue::Int(_)));
        assert_eq!(rs_fn.rows[0][5], SqlValue::String("0xdead01".into()));
        assert_eq!(rs_fn.rows[0][6], SqlValue::String("ad01".into()));
        assert_eq!(rs_fn.rows[0][7], SqlValue::String("hello world".into()));
        assert_eq!(rs_fn.rows[0][8], SqlValue::Null);
        assert_eq!(rs_fn.rows[0][9], SqlValue::Null);
        assert_eq!(rs_fn.rows[0][10], SqlValue::Int(1252));
        assert_eq!(rs_fn.rows[0][11], SqlValue::Int(1033));
        assert_eq!(rs_fn.rows[0][12], SqlValue::Int(38));
        assert_eq!(rs_fn.rows[0][13], SqlValue::Int(0));
        assert_eq!(rs_fn.rows[0][14], SqlValue::Null);
        assert_eq!(rs_fn.rows[0][15], SqlValue::Null);
    }

    #[test]
    fn v063_odbc_catalog_sps_and_api_cursors() {
        use pockettsql_types::SqlType;
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        sess.execute_batch(
            "CREATE TABLE dbo.ItemsV063 (id INT PRIMARY KEY, name VARCHAR(50));
             CREATE INDEX IX_ItemsV063_Name ON dbo.ItemsV063(name);
             INSERT INTO dbo.ItemsV063 VALUES (1, 'alpha'), (2, 'beta');
             CREATE PROCEDURE dbo.usp_EchoV063 @p1 INT, @p2 VARCHAR(20) OUTPUT AS
             BEGIN SET @p2 = 'ok'; RETURN @p1; END;",
        )
        .unwrap();

        // 1. ODBC / JDBC / SSMS catalog SPs
        let rs_dt = first_rs(sess.execute_batch("EXEC sp_datatype_info;").unwrap());
        assert!(rs_dt.rows.len() >= 20);
        assert_eq!(rs_dt.columns[0].name, "TYPE_NAME");
        let rs_dt_int = first_rs(sess.execute_batch("EXEC sp_datatype_info @data_type = 4;").unwrap());
        assert!(rs_dt_int.rows.iter().any(|r| r[0] == SqlValue::String("int".into())));

        let rs_si = first_rs(sess.execute_batch("EXEC sp_server_info;").unwrap());
        assert!(rs_si.rows.iter().any(|r| r[1] == SqlValue::String("DBMS_NAME".into())));

        let rs_stat = first_rs(sess.execute_batch("EXEC sp_statistics @table_name = N'ItemsV063';").unwrap());
        assert!(rs_stat.rows.len() >= 3); // table stat row + PK + IX_ItemsV063_Name
        assert!(rs_stat.rows.iter().any(|r| r[5] == SqlValue::String("IX_ItemsV063_Name".into())));

        let rs_sc = first_rs(sess.execute_batch("EXEC sp_special_columns @table_name = N'ItemsV063';").unwrap());
        assert_eq!(rs_sc.rows.len(), 1);
        assert_eq!(rs_sc.rows[0][1], SqlValue::String("id".into()));

        let rs_sps = first_rs(sess.execute_batch("EXEC sp_stored_procedures @sp_name = N'usp_EchoV063';").unwrap());
        assert_eq!(rs_sps.rows.len(), 1);

        let rs_spcols = first_rs(sess.execute_batch("EXEC sp_sproc_columns @procedure_name = N'usp_EchoV063';").unwrap());
        assert_eq!(rs_spcols.rows.len(), 3); // @RETURN_VALUE, @p1, @p2

        let rs_lock = first_rs(sess.execute_batch("EXEC sp_lock;").unwrap());
        assert_eq!(rs_lock.columns[0].name, "spid");

        // 2. sp_reset_connection resets SET options & session context
        sess.execute_batch(
            "SET DATEFIRST 1; SET ANSI_NULLS OFF; EXEC sp_set_session_context N'k', N'v';",
        )
        .unwrap();
        sess.execute_rpc(RpcCall {
            proc_name: "sp_reset_connection".into(),
            proc_id: None,
            params: vec![],
        })
        .unwrap();
        let rs_reset = first_rs(
            sess.execute_batch("SELECT @@DATEFIRST, SESSION_CONTEXT(N'k'), @@OPTIONS;")
                .unwrap(),
        );
        assert_eq!(rs_reset.rows[0][0], SqlValue::TinyInt(7));
        assert_eq!(rs_reset.rows[0][1], SqlValue::Null);
        assert_eq!(rs_reset.rows[0][2], SqlValue::Int(5496));

        // 3. Full API Cursor RPCs: sp_cursorprepare -> sp_cursorexecute -> sp_cursorfetch -> sp_cursor_list -> sp_describe_cursor -> sp_cursor (UPDATE/DELETE/INSERT/REFRESH) -> close -> unprepare
        let out_prep = sess
            .execute_rpc(RpcCall {
                proc_name: String::new(),
                proc_id: Some(3), // sp_cursorprepare
                params: vec![
                    RpcParam::simple(Some("@prepared_handle".into()), SqlValue::Null, SqlType::Int, true),
                    RpcParam::simple(Some("@params".into()), SqlValue::Null, SqlType::NVarChar(None), false),
                    RpcParam::simple(
                        Some("@stmt".into()),
                        SqlValue::String("SELECT id, name FROM dbo.ItemsV063 ORDER BY id".into()),
                        SqlType::NVarChar(None),
                        false,
                    ),
                ],
            })
            .unwrap();
        let prep_handle = out_prep
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ReturnValue { name, value, .. } if name == "@prepared_handle" => {
                    value.as_i64().ok().flatten()
                }
                _ => None,
            })
            .unwrap() as i32;

        let out_exec = sess
            .execute_rpc(RpcCall {
                proc_name: String::new(),
                proc_id: Some(4), // sp_cursorexecute
                params: vec![
                    RpcParam::simple(
                        Some("@prepared_handle".into()),
                        SqlValue::Int(prep_handle),
                        SqlType::Int,
                        false,
                    ),
                    RpcParam::simple(Some("@cursor".into()), SqlValue::Null, SqlType::Int, true),
                    RpcParam::simple(Some("@scrollopt".into()), SqlValue::Int(1), SqlType::Int, false),
                    RpcParam::simple(Some("@ccopt".into()), SqlValue::Int(4), SqlType::Int, false),
                    RpcParam::simple(Some("@rowcount".into()), SqlValue::Null, SqlType::Int, true),
                ],
            })
            .unwrap();
        let cursor_handle = out_exec
            .iter()
            .find_map(|o| match o {
                ExecOutput::ReturnValue { name, value, .. } if name == "@cursor" => {
                    value.as_i64().ok().flatten()
                }
                _ => None,
            })
            .unwrap() as i32;
        assert!(
            out_exec.iter().any(|o| matches!(
                o,
                ExecOutput::ReturnValue { name, value: SqlValue::Int(2), .. } if name == "@rowcount"
            ))
        );

        let rs_cl = first_rs(
            sess.execute_rpc(RpcCall {
                proc_name: "sp_cursor_list".into(),
                proc_id: None,
                params: vec![],
            })
            .unwrap(),
        );
        assert_eq!(rs_cl.rows.len(), 1);

        let rs_dc = first_rs(
            sess.execute_rpc(RpcCall {
                proc_name: "sp_describe_cursor".into(),
                proc_id: None,
                params: vec![
                    RpcParam::simple(None, SqlValue::Null, SqlType::Int, true),
                    RpcParam::simple(
                        Some("@cursor_source".into()),
                        SqlValue::String(cursor_handle.to_string()),
                        SqlType::NVarChar(None),
                        false,
                    ),
                ],
            })
            .unwrap(),
        );
        assert_eq!(rs_dc.rows[0][3], SqlValue::Int(2));

        // Positioned UPDATE on row 1
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(1), // sp_cursor
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cursor_handle), SqlType::Int, false),
                RpcParam::simple(Some("@optype".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@rownum".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@table".into()), SqlValue::Null, SqlType::NVarChar(None), false),
                RpcParam::simple(Some("@name".into()), SqlValue::String("alpha_upd".into()), SqlType::VarChar(Some(50)), false),
            ],
        })
        .unwrap();
        // Positioned DELETE on row 2
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(1),
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cursor_handle), SqlType::Int, false),
                RpcParam::simple(Some("@optype".into()), SqlValue::Int(2), SqlType::Int, false),
                RpcParam::simple(Some("@rownum".into()), SqlValue::Int(2), SqlType::Int, false),
                RpcParam::simple(Some("@table".into()), SqlValue::Null, SqlType::NVarChar(None), false),
            ],
        })
        .unwrap();
        // Positioned INSERT
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(1),
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cursor_handle), SqlType::Int, false),
                RpcParam::simple(Some("@optype".into()), SqlValue::Int(4), SqlType::Int, false),
                RpcParam::simple(Some("@rownum".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@table".into()), SqlValue::Null, SqlType::NVarChar(None), false),
                RpcParam::simple(Some("@id".into()), SqlValue::Int(3), SqlType::Int, false),
                RpcParam::simple(Some("@name".into()), SqlValue::String("gamma".into()), SqlType::VarChar(Some(50)), false),
            ],
        })
        .unwrap();

        let rs_after = first_rs(
            sess.execute_batch("SELECT id, name FROM dbo.ItemsV063 ORDER BY id;")
                .unwrap(),
        );
        assert_eq!(rs_after.rows.len(), 2);
        assert_eq!(rs_after.rows[0], vec![SqlValue::Int(1), SqlValue::String("alpha_upd".into())]);
        assert_eq!(rs_after.rows[1], vec![SqlValue::Int(3), SqlValue::String("gamma".into())]);

        // Close & unprepare
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(9),
            params: vec![RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cursor_handle), SqlType::Int, false)],
        })
        .unwrap();
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(6),
            params: vec![RpcParam::simple(Some("@prepared_handle".into()), SqlValue::Int(prep_handle), SqlType::Int, false)],
        })
        .unwrap();
    }

    #[test]
    fn v064_constraints_openquery_partitioning_roles() {
        use std::sync::Arc;
        use pockettsql_catalog::{LinkedServerClient, LinkedServerConfig};
        use pockettsql_types::{ColumnMeta, ResultSet, SqlError, SqlType};

        struct MockRemote;
        impl LinkedServerClient for MockRemote {
            fn execute_query(&self, _cfg: &LinkedServerConfig, sql: &str) -> Result<ResultSet, SqlError> {
                Ok(ResultSet {
                    columns: vec![
                        ColumnMeta::new("k", SqlType::Int, false, false),
                        ColumnMeta::new("sql_txt", SqlType::NVarChar(Some(100)), false, false),
                    ],
                    rows: vec![vec![SqlValue::Int(42), SqlValue::String(sql.to_string())]],
                })
            }
        }

        let inst = Instance::in_memory().unwrap();
        inst.set_linked_server_client(Some(Arc::new(MockRemote)));
        let eng = Engine::new(inst.clone());
        let mut sess = eng.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| -> ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .expect("expected ResultSet")
        };

        // 1. ALTER TABLE NOCHECK / CHECK / WITH CHECK CHECK CONSTRAINT + Msg 547
        sess.execute_batch(
            "CREATE TABLE dbo.ParentV064 (pid INT PRIMARY KEY);
             INSERT INTO dbo.ParentV064 VALUES (1);
             CREATE TABLE dbo.OrdV064 (
                id INT PRIMARY KEY,
                pid INT NULL,
                amt INT NOT NULL,
                CONSTRAINT CK_Pos CHECK (amt > 0),
                CONSTRAINT FK_Ord_Parent FOREIGN KEY (pid) REFERENCES dbo.ParentV064(pid)
             );
             INSERT INTO dbo.OrdV064 VALUES (1, 1, 10);",
        )
        .unwrap();

        // Disable CHECK & FK via NOCHECK
        sess.execute_batch(
            "ALTER TABLE dbo.OrdV064 NOCHECK CONSTRAINT CK_Pos;
             ALTER TABLE dbo.OrdV064 NOCHECK CONSTRAINT FK_Ord_Parent;
             INSERT INTO dbo.OrdV064 VALUES (2, 999, -5);",
        )
        .unwrap();

        // WITH CHECK CHECK fails with Msg 547 on existing bad row
        let err_ck = sess
            .execute_batch("ALTER TABLE dbo.OrdV064 WITH CHECK CHECK CONSTRAINT CK_Pos;")
            .unwrap_err();
        assert_eq!(err_ck.number, 547);

        // WITH NOCHECK CHECK re-enables for future rows without validating old rows, marks is_not_trusted=1
        sess.execute_batch("ALTER TABLE dbo.OrdV064 WITH NOCHECK CHECK CONSTRAINT CK_Pos;")
            .unwrap();
        let err_new = sess
            .execute_batch("INSERT INTO dbo.OrdV064 VALUES (3, NULL, -1);")
            .unwrap_err();
        assert_eq!(err_new.number, 547);

        let rs_untrust = first_rs(
            sess.execute_batch(
                "SELECT is_disabled, is_not_trusted FROM sys.check_constraints WHERE name = N'CK_Pos';",
            )
            .unwrap(),
        );
        assert_eq!(rs_untrust.rows[0][0], SqlValue::Bit(false));
        assert_eq!(rs_untrust.rows[0][1], SqlValue::Bit(true));

        // Clean bad row, then WITH CHECK CHECK ALL succeeds & resets is_not_trusted=0
        sess.execute_batch(
            "DELETE FROM dbo.OrdV064 WHERE id = 2;
             ALTER TABLE dbo.OrdV064 WITH CHECK CHECK CONSTRAINT ALL;",
        )
        .unwrap();
        let rs_trust = first_rs(
            sess.execute_batch(
                "SELECT is_disabled, is_not_trusted FROM sys.check_constraints WHERE name = N'CK_Pos';",
            )
            .unwrap(),
        );
        assert_eq!(rs_trust.rows[0][0], SqlValue::Bit(false));
        assert_eq!(rs_trust.rows[0][1], SqlValue::Bit(false));

        // 2. OPENQUERY
        sess.execute_batch("EXEC sp_addlinkedserver @server = N'RemoteA';")
            .unwrap();
        let rs_oq = first_rs(
            sess.execute_batch("SELECT k, sql_txt FROM OPENQUERY(RemoteA, 'SELECT 42 AS k');")
                .unwrap(),
        );
        assert_eq!(rs_oq.rows[0][0], SqlValue::Int(42));
        assert_eq!(rs_oq.rows[0][1], SqlValue::String("SELECT 42 AS k".into()));

        // 3. Partitioning (RANGE LEFT, RANGE RIGHT, sys views, $PARTITION)
        sess.execute_batch(
            "CREATE PARTITION FUNCTION pf_left (INT) AS RANGE LEFT FOR VALUES (10, 20);
             CREATE PARTITION FUNCTION pf_right (INT) AS RANGE RIGHT FOR VALUES (10, 20);
             CREATE PARTITION SCHEME ps_left AS PARTITION pf_left ALL TO ([PRIMARY]);",
        )
        .unwrap();
        let rs_part = first_rs(
            sess.execute_batch(
                "SELECT
                    $PARTITION.pf_left(NULL),
                    $PARTITION.pf_left(10),
                    $PARTITION.pf_left(11),
                    $PARTITION.pf_left(20),
                    $PARTITION.pf_left(25),
                    $PARTITION.pf_right(9),
                    $PARTITION.pf_right(10),
                    $PARTITION.pf_right(19),
                    $PARTITION.pf_right(20),
                    (SELECT COUNT(*) FROM sys.partition_functions),
                    (SELECT COUNT(*) FROM sys.partition_schemes);",
            )
            .unwrap(),
        );
        assert_eq!(rs_part.rows[0][0], SqlValue::Int(1));
        assert_eq!(rs_part.rows[0][1], SqlValue::Int(1));
        assert_eq!(rs_part.rows[0][2], SqlValue::Int(2));
        assert_eq!(rs_part.rows[0][3], SqlValue::Int(2));
        assert_eq!(rs_part.rows[0][4], SqlValue::Int(3));
        assert_eq!(rs_part.rows[0][5], SqlValue::Int(1));
        assert_eq!(rs_part.rows[0][6], SqlValue::Int(2));
        assert_eq!(rs_part.rows[0][7], SqlValue::Int(2));
        assert_eq!(rs_part.rows[0][8], SqlValue::Int(3));
        assert_eq!(rs_part.rows[0][9], SqlValue::Int(2));
        assert_eq!(rs_part.rows[0][10], SqlValue::Int(1));
        sess.execute_batch("DROP PARTITION SCHEME ps_left; DROP PARTITION FUNCTION pf_left; DROP PARTITION FUNCTION pf_right;")
            .unwrap();

        // 4. Fixed DB roles + Ownership chaining + Dynamic SQL chain break + DDL cache invalidation
        sess.execute_batch(
            "CREATE USER reader_u WITHOUT LOGIN;
             EXEC sp_addrolemember N'db_datareader', N'reader_u';
             CREATE PROCEDURE dbo.usp_ReadOrd AS BEGIN SELECT COUNT(*) FROM dbo.OrdV064; END;
             CREATE PROCEDURE dbo.usp_DynOrd AS BEGIN EXEC sp_executesql N'SELECT COUNT(*) FROM dbo.OrdV064'; END;
             GRANT EXECUTE ON dbo.usp_ReadOrd TO reader_u;
             GRANT EXECUTE ON dbo.usp_DynOrd TO reader_u;
             CREATE USER ddl_u WITHOUT LOGIN;
             EXEC sp_addrolemember N'db_ddladmin', N'ddl_u';",
        )
        .unwrap();

        // Check reader_u can SELECT, cannot INSERT (229), cannot CREATE TABLE (262)
        sess.execute_batch("EXECUTE AS USER = 'reader_u';").unwrap();
        let rs_r = first_rs(sess.execute_batch("SELECT COUNT(*) FROM dbo.OrdV064;").unwrap());
        assert_eq!(rs_r.rows[0][0], SqlValue::Int(1));
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.OrdV064 VALUES (10, 1, 5);").unwrap_err().number,
            229
        );
        assert_eq!(
            sess.execute_batch("CREATE TABLE dbo.DeniedTbl (id INT);").unwrap_err().number,
            262
        );
        sess.execute_batch("REVERT;").unwrap();

        // Add db_denydatareader -> direct SELECT denied, dbo proc ownership chaining allowed, dynamic SQL denied
        sess.execute_batch("EXEC sp_addrolemember N'db_denydatareader', N'reader_u';")
            .unwrap();
        sess.execute_batch("EXECUTE AS USER = 'reader_u';").unwrap();
        assert_eq!(
            sess.execute_batch("SELECT COUNT(*) FROM dbo.OrdV064;").unwrap_err().number,
            229
        );
        let rs_chain = first_rs(sess.execute_batch("EXEC dbo.usp_ReadOrd;").unwrap());
        assert_eq!(rs_chain.rows[0][0], SqlValue::Int(1));
        assert_eq!(
            sess.execute_batch("EXEC dbo.usp_DynOrd;").unwrap_err().number,
            229
        );
        sess.execute_batch("REVERT;").unwrap();

        // db_ddladmin + DDL cache invalidation
        sess.execute_batch("EXECUTE AS USER = 'ddl_u';").unwrap();
        sess.execute_batch("CREATE TABLE dbo.DdlU (id INT); ALTER TABLE dbo.DdlU ADD tag VARCHAR(20) NULL;")
            .unwrap();
        sess.execute_batch("REVERT;").unwrap();
        let rs_ddl = first_rs(sess.execute_batch("SELECT id, tag FROM dbo.DdlU;").unwrap());
        assert_eq!(rs_ddl.columns.len(), 2);
    }

    #[test]
    fn v067_uddt_temp_bulk_insert_exec_output_and_columns_updated() {
        use pockettsql_types::{ResultSet, SqlType};
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        let first_rs = |outs: Vec<ExecOutput>| -> ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(rs) => Some(rs),
                    _ => None,
                })
                .expect("expected result set")
        };

        // 1. Scalar UDDTs via CREATE TYPE ... FROM ... and sp_addtype / sp_droptype
        sess.execute_batch(
            "CREATE TYPE dbo.PhoneType FROM NVARCHAR(20) NOT NULL;
             EXEC sp_addtype @typename = 'dbo.MoneyAmt', @phystype = 'decimal(10, 2)', @nulltype = 'NOT NULL';
             CREATE TABLE dbo.CustomersV067 (
                 Id INT IDENTITY(1,1) PRIMARY KEY,
                 Phone dbo.PhoneType,
                 Bal dbo.MoneyAmt
             );
             CREATE FUNCTION dbo.fn_EchoPhone(@p dbo.PhoneType) RETURNS dbo.PhoneType
             AS BEGIN
                 RETURN @p;
             END;
             DECLARE @ph dbo.PhoneType = N'+905551112233';
             INSERT INTO dbo.CustomersV067 (Phone, Bal) VALUES (dbo.fn_EchoPhone(@ph), CAST(42.5 AS dbo.MoneyAmt));",
        )
        .unwrap();

        let rs_cust = first_rs(
            sess.execute_batch(
                "SELECT Phone, Bal FROM dbo.CustomersV067;
                 SELECT name, is_user_defined, is_nullable FROM sys.types WHERE is_user_defined = 1 AND is_table_type = 0 ORDER BY name;
                 SELECT DOMAIN_NAME, DATA_TYPE FROM INFORMATION_SCHEMA.DOMAINS WHERE DATA_TYPE <> 'table type' ORDER BY DOMAIN_NAME;",
            )
            .unwrap(),
        );
        assert_eq!(rs_cust.rows[0][0], SqlValue::String("+905551112233".into()));
        assert_eq!(rs_cust.rows[0][1].to_display_string(), "42.50");

        // NOT NULL inherited from dbo.PhoneType must reject NULL
        assert!(
            sess.execute_batch("INSERT INTO dbo.CustomersV067 (Phone, Bal) VALUES (NULL, 1.0);")
                .is_err()
        );

        let rs_sys_ty = sess
            .execute_batch(
                "SELECT name, is_user_defined, is_nullable FROM sys.types WHERE is_user_defined = 1 AND is_table_type = 0 ORDER BY name;",
            )
            .unwrap();
        let rs_ty = first_rs(rs_sys_ty);
        assert_eq!(rs_ty.rows.len(), 2);
        assert_eq!(rs_ty.rows[0][0], SqlValue::String("MoneyAmt".into()));
        assert_eq!(rs_ty.rows[1][0], SqlValue::String("PhoneType".into()));

        // Drop UDDTs via DROP TYPE and sp_droptype
        sess.execute_batch(
            "CREATE TYPE dbo.TempAlias FROM INT NULL;
             DROP TYPE dbo.TempAlias;
             EXEC sp_addtype 'dbo.TempAlias2', 'INT', 'NULL';
             EXEC sp_droptype 'dbo.TempAlias2';",
        )
        .unwrap();

        // 2. #temp BulkCopy (INSERT BULK + apply_bulk_load)
        sess.execute_batch("CREATE TABLE #BulkTemp (Id INT NOT NULL, Label NVARCHAR(30) NOT NULL);")
            .unwrap();
        sess.execute_batch("INSERT BULK #BulkTemp (Id INT, Label NVARCHAR(30));")
            .unwrap();
        let bulk_rows = vec![
            vec![SqlValue::Int(10), SqlValue::String("ten".into())],
            vec![SqlValue::Int(20), SqlValue::String("twenty".into())],
        ];
        let inserted = sess
            .execute_bulk_rows(&["Id".into(), "Label".into()], bulk_rows)
            .unwrap();
        assert_eq!(inserted, 2);
        let rs_bt = first_rs(
            sess.execute_batch("SELECT Id, Label FROM #BulkTemp ORDER BY Id;").unwrap(),
        );
        assert_eq!(rs_bt.rows.len(), 2);
        assert_eq!(rs_bt.rows[1][1], SqlValue::String("twenty".into()));

        // 3. INSERT ... EXEC ... OUTPUT & EXEC ... WITH RESULT SETS
        sess.execute_batch(
            "CREATE PROCEDURE dbo.usp_GenItems @n INT AS
             BEGIN
                 SELECT @n AS Code, N'item_' + CAST(@n AS NVARCHAR(10)) AS Name;
             END;
             CREATE TABLE dbo.DestV067 (
                 Id INT IDENTITY(100, 1) PRIMARY KEY,
                 Code INT NOT NULL,
                 Name NVARCHAR(40) NOT NULL
             );
             CREATE TABLE #CapOut (NewId INT, NewName NVARCHAR(40));
             INSERT INTO dbo.DestV067 (Code, Name)
             OUTPUT INSERTED.Id, INSERTED.Name INTO #CapOut (NewId, NewName)
             EXEC dbo.usp_GenItems @n = 7;",
        )
        .unwrap();
        let rs_cap = first_rs(sess.execute_batch("SELECT NewId, NewName FROM #CapOut;").unwrap());
        assert_eq!(rs_cap.rows.len(), 1);
        assert_eq!(rs_cap.rows[0][0], SqlValue::Int(100));
        assert_eq!(rs_cap.rows[0][1], SqlValue::String("item_7".into()));

        let rs_wrs = first_rs(
            sess.execute_batch(
                "EXEC dbo.usp_GenItems @n = 9 WITH RESULT SETS ((ItemCode BIGINT NOT NULL, ItemLabel NVARCHAR(50) NULL));",
            )
            .unwrap(),
        );
        assert_eq!(rs_wrs.columns[0].name, "ItemCode");
        assert_eq!(rs_wrs.columns[0].sql_type, SqlType::BigInt);
        assert_eq!(rs_wrs.rows[0][0], SqlValue::BigInt(9));
        assert_eq!(rs_wrs.rows[0][1], SqlValue::String("item_9".into()));

        assert_eq!(
            sess.execute_batch("EXEC dbo.usp_GenItems @n = 1 WITH RESULT SETS NONE;")
                .unwrap_err()
                .number,
            11535
        );
        assert_eq!(
            sess.execute_batch("EXEC dbo.usp_GenItems @n = 1 WITH RESULT SETS ((OnlyOne INT));")
                .unwrap_err()
                .number,
            11537
        );

        // 4. Trigger UPDATE(col) and COLUMNS_UPDATED()
        sess.execute_batch(
            "CREATE TABLE dbo.AuditTarget (Id INT PRIMARY KEY, A INT, B NVARCHAR(20), C INT);
             CREATE TABLE dbo.AuditLog (Ev NVARCHAR(20), UpdB BIT, Mask VARBINARY(16));
             CREATE TRIGGER dbo.tr_AuditTarget ON dbo.AuditTarget AFTER INSERT, UPDATE AS
             BEGIN
                 INSERT INTO dbo.AuditLog (Ev, UpdB, Mask)
                 SELECT CASE WHEN EXISTS(SELECT 1 FROM deleted) THEN N'UPD' ELSE N'INS' END,
                        CASE WHEN UPDATE(B) THEN CAST(1 AS BIT) ELSE CAST(0 AS BIT) END,
                        COLUMNS_UPDATED();
             END;
             INSERT INTO dbo.AuditTarget (Id, A, B, C) VALUES (1, 10, N'x', 30);
             UPDATE dbo.AuditTarget SET A = 11 WHERE Id = 1;
             UPDATE dbo.AuditTarget SET B = N'y', C = 31 WHERE Id = 1;",
        )
        .unwrap();
        let rs_aud = first_rs(
            sess.execute_batch("SELECT Ev, CAST(UpdB AS INT), Mask FROM dbo.AuditLog ORDER BY Ev, UpdB;")
                .unwrap(),
        );
        assert_eq!(rs_aud.rows.len(), 3);
        // INSERT sets all 4 bits (0x0F); UPDATE A sets bit 1 (0x02); UPDATE B,C sets bits 2&3 (0x0C)
        let masks: Vec<(String, i64, Vec<u8>)> = rs_aud
            .rows
            .iter()
            .map(|r| {
                let b = match &r[2] {
                    SqlValue::Binary(v) => v.clone(),
                    _ => Vec::new(),
                };
                (
                    r[0].to_display_string(),
                    r[1].as_i64().unwrap().unwrap(),
                    b,
                )
            })
            .collect();
        assert!(masks.contains(&("INS".into(), 1, vec![0x0F])));
        assert!(masks.contains(&("UPD".into(), 0, vec![0x02])));
        assert!(masks.contains(&("UPD".into(), 1, vec![0x0C])));
    }

    #[test]
    fn v068_scrollable_cursors_procid_set_options_and_waitfor_time() {
        use pockettsql_types::ResultSet;
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        let first_rs = |outs: Vec<ExecOutput>| -> ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(rs) => Some(rs),
                    _ => None,
                })
                .expect("expected result set")
        };

        // 1. Scrollable cursor (FIRST/LAST/PRIOR/NEXT/ABSOLUTE/RELATIVE) + CURSOR_STATUS + @@CURSOR_ROWS
        sess.execute_batch(
            "CREATE TABLE dbo.CurSrc (Id INT PRIMARY KEY, Val NVARCHAR(10));
             INSERT INTO dbo.CurSrc VALUES (1, N'one'), (2, N'two'), (3, N'three'), (4, N'four');
             DECLARE @a INT, @b INT, @c INT, @d INT, @e INT, @f INT;
             DECLARE @st_closed SMALLINT, @st_open SMALLINT, @cr_open INT;
             DECLARE c_scroll CURSOR LOCAL SCROLL STATIC FOR SELECT Id FROM dbo.CurSrc ORDER BY Id;
             SET @st_closed = CURSOR_STATUS('local', 'c_scroll');
             OPEN c_scroll;
             SET @st_open = CURSOR_STATUS('local', 'c_scroll');
             SET @cr_open = @@CURSOR_ROWS;
             FETCH LAST FROM c_scroll INTO @a;
             FETCH PRIOR FROM c_scroll INTO @b;
             FETCH FIRST FROM c_scroll INTO @c;
             FETCH NEXT FROM c_scroll INTO @d;
             FETCH ABSOLUTE 4 FROM c_scroll INTO @e;
             FETCH RELATIVE -2 FROM c_scroll INTO @f;
             CLOSE c_scroll;
             DEALLOCATE c_scroll;
             SELECT @st_closed AS st_closed, @st_open AS st_open, @cr_open AS cr_open,
                    @a AS last_v, @b AS prior_v, @c AS first_v, @d AS next_v, @e AS abs_v, @f AS rel_v,
                    CURSOR_STATUS('local', 'c_scroll') AS st_dealloc;",
        )
        .unwrap();
        // Re-run into a persistent check table to inspect returned values cleanly:
        let rs_cur = first_rs(
            sess.execute_batch(
                "DECLARE @a INT, @b INT, @c INT, @d INT, @e INT, @f INT;
                 DECLARE @st_closed SMALLINT, @st_open SMALLINT, @cr_open INT;
                 DECLARE c_s2 CURSOR LOCAL SCROLL STATIC FOR SELECT Id FROM dbo.CurSrc ORDER BY Id;
                 SET @st_closed = CURSOR_STATUS('local', 'c_s2');
                 OPEN c_s2;
                 SET @st_open = CURSOR_STATUS('local', 'c_s2');
                 SET @cr_open = @@CURSOR_ROWS;
                 FETCH LAST FROM c_s2 INTO @a;
                 FETCH PRIOR FROM c_s2 INTO @b;
                 FETCH FIRST FROM c_s2 INTO @c;
                 FETCH NEXT FROM c_s2 INTO @d;
                 FETCH ABSOLUTE 4 FROM c_s2 INTO @e;
                 FETCH RELATIVE -2 FROM c_s2 INTO @f;
                 CLOSE c_s2;
                 DEALLOCATE c_s2;
                 SELECT @st_closed, @st_open, @cr_open, @a, @b, @c, @d, @e, @f, CURSOR_STATUS('local', 'c_s2');",
            )
            .unwrap(),
        );
        assert_eq!(rs_cur.rows[0][0], SqlValue::SmallInt(-1));
        assert_eq!(rs_cur.rows[0][1], SqlValue::SmallInt(1));
        assert_eq!(rs_cur.rows[0][2], SqlValue::Int(4));
        assert_eq!(rs_cur.rows[0][3], SqlValue::Int(4)); // LAST
        assert_eq!(rs_cur.rows[0][4], SqlValue::Int(3)); // PRIOR
        assert_eq!(rs_cur.rows[0][5], SqlValue::Int(1)); // FIRST
        assert_eq!(rs_cur.rows[0][6], SqlValue::Int(2)); // NEXT
        assert_eq!(rs_cur.rows[0][7], SqlValue::Int(4)); // ABSOLUTE 4
        assert_eq!(rs_cur.rows[0][8], SqlValue::Int(2)); // RELATIVE -2
        assert_eq!(rs_cur.rows[0][9], SqlValue::SmallInt(-3)); // deallocated

        // Forward-only non-NEXT -> Msg 16911
        let err_fo = sess
            .execute_batch(
                "DECLARE c_fo CURSOR FORWARD_ONLY FOR SELECT Id FROM dbo.CurSrc ORDER BY Id;
                 OPEN c_fo;
                 FETCH PRIOR FROM c_fo;",
            )
            .unwrap_err();
        assert_eq!(err_fo.number, 16911);
        let _ = sess.execute_batch("CLOSE GLOBAL c_fo; DEALLOCATE GLOBAL c_fo;");

        // 2. DECLARE @c CURSOR, SET @c = CURSOR FOR ..., CURSOR VARYING OUTPUT SP
        let rs_cvar = first_rs(
            sess.execute_batch(
                "CREATE PROCEDURE dbo.usp_OpenOutCur @out_cur CURSOR VARYING OUTPUT AS
                 BEGIN
                     SET @out_cur = CURSOR SCROLL FOR SELECT Id FROM dbo.CurSrc ORDER BY Id DESC;
                     OPEN @out_cur;
                 END;
                 DECLARE @mc CURSOR, @st_unassigned SMALLINT, @v1 INT, @v2 INT;
                 SET @st_unassigned = CURSOR_STATUS('variable', '@mc');
                 EXEC dbo.usp_OpenOutCur @out_cur = @mc OUTPUT;
                 FETCH NEXT FROM @mc INTO @v1;
                 FETCH LAST FROM @mc INTO @v2;
                 SELECT @st_unassigned, CURSOR_STATUS('variable', '@mc'), @v1, @v2;
                 CLOSE @mc;
                 DEALLOCATE @mc;",
            )
            .unwrap(),
        );
        assert_eq!(rs_cvar.rows[0][0], SqlValue::SmallInt(-2));
        assert_eq!(rs_cvar.rows[0][1], SqlValue::SmallInt(1));
        assert_eq!(rs_cvar.rows[0][2], SqlValue::Int(4));
        assert_eq!(rs_cvar.rows[0][3], SqlValue::Int(1));

        // 3. @@PROCID (top-level 0, inside SP, inside UDF, inside trigger) + @@DBTS + @@TEXTSIZE + @@MAX_PRECISION + @@SERVICENAME
        let rs_sys = first_rs(
            sess.execute_batch(
                "CREATE PROCEDURE dbo.usp_PidCheck AS BEGIN SELECT @@PROCID AS p; END;
                 GO
                 CREATE FUNCTION dbo.fn_PidCheck() RETURNS INT AS BEGIN RETURN @@PROCID; END;
                 GO
                 CREATE TABLE dbo.PidTrigTbl (Id INT PRIMARY KEY);
                 CREATE TABLE dbo.PidTrigLog (Pid INT);
                 GO
                 CREATE TRIGGER dbo.tr_PidCheck ON dbo.PidTrigTbl AFTER INSERT AS
                 BEGIN
                     INSERT INTO dbo.PidTrigLog (Pid) VALUES (@@PROCID);
                 END;
                 GO
                 INSERT INTO dbo.PidTrigTbl (Id) VALUES (1);
                 SELECT @@PROCID AS top_pid, dbo.fn_PidCheck() AS fn_pid,
                        (SELECT TOP 1 Pid FROM dbo.PidTrigLog) AS tr_pid,
                        @@MAX_PRECISION AS max_p, @@SERVICENAME AS svc, @@TEXTSIZE AS ts, @@DBTS AS dbts;",
            )
            .unwrap(),
        );
        assert_eq!(rs_sys.rows[0][0], SqlValue::Int(0));
        assert!(rs_sys.rows[0][1].as_i64().unwrap().unwrap() > 0);
        assert!(rs_sys.rows[0][2].as_i64().unwrap().unwrap() > 0);
        assert_eq!(rs_sys.rows[0][3], SqlValue::TinyInt(38));
        assert_eq!(rs_sys.rows[0][4], SqlValue::String("MSSQLSERVER".into()));
        assert_eq!(rs_sys.rows[0][5], SqlValue::Int(2_147_483_647));
        assert!(matches!(rs_sys.rows[0][6], SqlValue::Binary(ref b) if b.len() == 8));
        let rs_sp_pid = first_rs(sess.execute_batch("EXEC dbo.usp_PidCheck;").unwrap());
        assert!(rs_sp_pid.rows[0][0].as_i64().unwrap().unwrap() > 0);

        // 4. SET TEXTSIZE, SET NOEXEC, SET SHOWPLAN_ALL, SET NUMERIC_ROUNDABORT
        let rs_ts = first_rs(
            sess.execute_batch(
                "SET TEXTSIZE 4;
                 SELECT N'abcdefg' AS s, @@TEXTSIZE AS ts;",
            )
            .unwrap(),
        );
        assert_eq!(rs_ts.rows[0][0], SqlValue::String("abcd".into()));
        assert_eq!(rs_ts.rows[0][1], SqlValue::Int(4));
        sess.execute_batch("SET TEXTSIZE -1;").unwrap();

        let noexec_outs = sess
            .execute_batch(
                "SET NOEXEC ON;
                 INSERT INTO dbo.CurSrc VALUES (999, N'skip');
                 SELECT 1 AS skipped;
                 SET NOEXEC OFF;",
            )
            .unwrap();
        assert!(!noexec_outs.iter().any(|o| matches!(o, ExecOutput::ResultSet(_))));
        let rs_after_noexec = first_rs(
            sess.execute_batch("SELECT COUNT(*) FROM dbo.CurSrc WHERE Id = 999;")
                .unwrap(),
        );
        assert_eq!(rs_after_noexec.rows[0][0], SqlValue::Int(0));

        let rs_spa = first_rs(
            sess.execute_batch(
                "SET SHOWPLAN_ALL ON;
                 SELECT Id, Val FROM dbo.CurSrc WHERE Id = 1;
                 SET SHOWPLAN_ALL OFF;",
            )
            .unwrap(),
        );
        assert_eq!(rs_spa.columns.len(), 18);
        assert_eq!(rs_spa.columns[0].name, "StmtText");
        assert_eq!(rs_spa.columns[4].name, "PhysicalOp");

        let err_ra = sess
            .execute_batch(
                "SET NUMERIC_ROUNDABORT ON;
                 SELECT CAST(1.234 AS DECIMAL(5, 2));",
            )
            .unwrap_err();
        assert_eq!(err_ra.number, 8115);
        sess.execute_batch("SET NUMERIC_ROUNDABORT OFF;").unwrap();

        // 5. WAITFOR TIME
        sess.execute_batch(
            "DECLARE @t VARCHAR(12) = CONVERT(VARCHAR(12), DATEADD(MILLISECOND, 30, GETDATE()), 114);
             WAITFOR TIME @t;",
        )
        .unwrap();
    }

    #[test]
    fn v069_babelfish_functions_and_server_db_roles() {
        use pockettsql_types::ResultSet;
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        let first_rs = |outs: Vec<ExecOutput>| -> ResultSet {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(rs) => Some(rs),
                    _ => None,
                })
                .expect("expected result set")
        };

        // 1. Date constructors + Msg 289 on invalid parts
        let rs_dt = first_rs(
            sess.execute_batch(
                "SELECT CAST(DATETIMEFROMPARTS(2025, 6, 15, 14, 30, 5, 123) AS NVARCHAR(30)),
                        CAST(SMALLDATETIMEFROMPARTS(2025, 6, 15, 14, 30) AS NVARCHAR(30)),
                        CAST(DATETIMEOFFSETFROMPARTS(2025, 6, 15, 14, 30, 5, 50, 3, 0, 2) AS NVARCHAR(40)),
                        DATETIMEFROMPARTS(2025, NULL, 1, 0, 0, 0, 0);",
            )
            .unwrap(),
        );
        assert!(rs_dt.rows[0][0].to_display_string().starts_with("2025-06-15 14:30:05"));
        assert!(rs_dt.rows[0][1].to_display_string().starts_with("2025-06-15 14:30:00"));
        assert!(rs_dt.rows[0][2].to_display_string().contains("+03:00"));
        assert_eq!(rs_dt.rows[0][3], SqlValue::Null);

        assert_eq!(
            sess.execute_batch("SELECT DATETIMEFROMPARTS(2025, 2, 30, 0, 0, 0, 0);")
                .unwrap_err()
                .number,
            289
        );
        assert_eq!(
            sess.execute_batch("SELECT SMALLDATETIMEFROMPARTS(2080, 1, 1, 0, 0);")
                .unwrap_err()
                .number,
            289
        );
        assert_eq!(
            sess.execute_batch("SELECT DATETIMEOFFSETFROMPARTS(2025, 1, 1, 0, 0, 0, 0, 15, 0, 0);")
                .unwrap_err()
                .number,
            289
        );

        // 2. CONNECTIONPROPERTY, SESSIONPROPERTY, FILEGROUP_*, FULLTEXTSERVICEPROPERTY, CURRENT_REQUEST_ID, MIN_ACTIVE_ROWVERSION
        let rs_props = first_rs(
            sess.execute_batch(
                "SET ANSI_NULLS OFF;
                 SELECT CONNECTIONPROPERTY('net_transport'),
                        CONNECTIONPROPERTY('protocol_type'),
                        CONNECTIONPROPERTY('auth_scheme'),
                        CONNECTIONPROPERTY('client_net_address'),
                        SESSIONPROPERTY('ANSI_NULLS'),
                        SESSIONPROPERTY('QUOTED_IDENTIFIER'),
                        SESSIONPROPERTY('UNKNOWN_PROP'),
                        FILEGROUP_NAME(1),
                        FILEGROUP_ID(N'PRIMARY'),
                        FILEGROUP_ID(N'MISSING'),
                        FULLTEXTSERVICEPROPERTY('IsFulltextInstalled'),
                        CURRENT_REQUEST_ID(),
                        CASE WHEN MIN_ACTIVE_ROWVERSION() > @@DBTS THEN 1 ELSE 0 END;
                 SET ANSI_NULLS ON;",
            )
            .unwrap(),
        );
        assert_eq!(rs_props.rows[0][0], SqlValue::String("TCP".into()));
        assert_eq!(rs_props.rows[0][1], SqlValue::String("TSQL".into()));
        assert_eq!(rs_props.rows[0][2], SqlValue::String("SQL".into()));
        assert_eq!(rs_props.rows[0][3], SqlValue::String("127.0.0.1".into()));
        assert_eq!(rs_props.rows[0][4], SqlValue::Int(0));
        assert_eq!(rs_props.rows[0][5], SqlValue::Int(1));
        assert_eq!(rs_props.rows[0][6], SqlValue::Null);
        assert_eq!(rs_props.rows[0][7], SqlValue::String("PRIMARY".into()));
        assert_eq!(rs_props.rows[0][8], SqlValue::Int(1));
        assert_eq!(rs_props.rows[0][9], SqlValue::Null);
        assert_eq!(rs_props.rows[0][10], SqlValue::Int(1));
        assert!(rs_props.rows[0][11].as_i64().unwrap().unwrap() >= 1);
        assert_eq!(rs_props.rows[0][12], SqlValue::Int(1));

        // 3. CURRENT_TRANSACTION_ID steady within BEGIN TRAN, advances across auto-commit
        let rs_tx = first_rs(
            sess.execute_batch(
                "BEGIN TRAN;
                 DECLARE @t1 BIGINT = CURRENT_TRANSACTION_ID();
                 DECLARE @t2 BIGINT = CURRENT_TRANSACTION_ID();
                 COMMIT;
                 DECLARE @t3 BIGINT = CURRENT_TRANSACTION_ID();
                 SELECT @t1, @t2, @t3;",
            )
            .unwrap(),
        );
        let t1 = rs_tx.rows[0][0].as_i64().unwrap().unwrap();
        let t2 = rs_tx.rows[0][1].as_i64().unwrap().unwrap();
        let t3 = rs_tx.rows[0][2].as_i64().unwrap().unwrap();
        assert_eq!(t1, t2);
        assert!(t3 > t1);

        // 4. INDEXKEY_PROPERTY & STATS_DATE
        sess.execute_batch(
            "CREATE TABLE dbo.IdxStatsTbl (Id INT NOT NULL PRIMARY KEY, Code INT NOT NULL);
             CREATE NONCLUSTERED INDEX IX_IdxStatsTbl_Code ON dbo.IdxStatsTbl (Code DESC);",
        )
        .unwrap();
        let rs_meta = first_rs(
            sess.execute_batch(
                "DECLARE @oid INT = OBJECT_ID('dbo.IdxStatsTbl');
                 DECLARE @iid INT = (SELECT index_id FROM sys.indexes WHERE object_id = @oid AND name = N'IX_IdxStatsTbl_Code');
                 SELECT INDEXKEY_PROPERTY(@oid, @iid, 1, N'ColumnId'),
                        INDEXKEY_PROPERTY(@oid, @iid, 1, N'IsDescending'),
                        STATS_DATE(@oid, @iid),
                        STATS_DATE(@oid, 9999);",
            )
            .unwrap(),
        );
        assert_eq!(rs_meta.rows[0][0], SqlValue::Int(2));
        assert_eq!(rs_meta.rows[0][1], SqlValue::Int(1));
        assert!(!rs_meta.rows[0][2].is_null());
        assert_eq!(rs_meta.rows[0][3], SqlValue::Null);

        // 5. Server roles, SUSER_ID/SUSER_SID, IS_SRVROLEMEMBER, IS_ROLEMEMBER & fixed DB roles
        let rs_roles = first_rs(
            sess.execute_batch(
                "CREATE LOGIN app_ops WITH PASSWORD = N'OpsPass!123', CHECK_POLICY = OFF;
                 CREATE SERVER ROLE audit_role;
                 ALTER SERVER ROLE audit_role ADD MEMBER app_ops;
                 EXEC sp_addsrvrolemember N'app_ops', N'dbcreator';
                 SELECT SUSER_ID(N'sa'), SUSER_ID(N'app_ops'), SUSER_ID(N'no_such_login'),
                        SUSER_SID(N'sa'), SUSER_SID(N'app_ops'),
                        IS_SRVROLEMEMBER(N'sysadmin', N'sa'),
                        IS_SRVROLEMEMBER(N'audit_role', N'app_ops'),
                        IS_SRVROLEMEMBER(N'dbcreator', N'app_ops'),
                        IS_SRVROLEMEMBER(N'sysadmin', N'app_ops'),
                        IS_SRVROLEMEMBER(N'no_role');",
            )
            .unwrap(),
        );
        assert_eq!(rs_roles.rows[0][0], SqlValue::Int(1));
        assert!(rs_roles.rows[0][1].as_i64().unwrap().unwrap() > 1);
        assert_eq!(rs_roles.rows[0][2], SqlValue::Null);
        assert!(matches!(rs_roles.rows[0][3], SqlValue::Binary(_)));
        assert!(matches!(rs_roles.rows[0][4], SqlValue::Binary(ref b) if b.len() > 1));
        assert_eq!(rs_roles.rows[0][5], SqlValue::Int(1));
        assert_eq!(rs_roles.rows[0][6], SqlValue::Int(1));
        assert_eq!(rs_roles.rows[0][7], SqlValue::Int(1));
        assert_eq!(rs_roles.rows[0][8], SqlValue::Int(0));
        assert_eq!(rs_roles.rows[0][9], SqlValue::Null);

        sess.execute_batch(
            "CREATE TABLE dbo.SecData (Id INT PRIMARY KEY, Note NVARCHAR(20));
             INSERT INTO dbo.SecData VALUES (1, N'ok');
             CREATE USER sec_u FOR LOGIN app_ops;
             CREATE USER acc_u WITHOUT LOGIN;
             CREATE USER w_u WITHOUT LOGIN;
             EXEC sp_addrolemember N'db_accessadmin', N'acc_u';
             EXEC sp_addrolemember N'db_datawriter', N'w_u';
             EXEC sp_addrolemember N'db_securityadmin', N'sec_u';
             SELECT IS_ROLEMEMBER(N'db_securityadmin', N'sec_u'),
                    IS_ROLEMEMBER(N'db_owner', N'sec_u'),
                    IS_ROLEMEMBER(N'missing_role', N'sec_u');",
        )
        .unwrap();

        // acc_u (db_accessadmin) can CREATE USER, cannot CREATE ROLE (15247)
        sess.execute_batch("EXECUTE AS USER = 'acc_u';").unwrap();
        sess.execute_batch("CREATE USER tmp_u1 WITHOUT LOGIN; DROP USER tmp_u1;")
            .unwrap();
        assert_eq!(
            sess.execute_batch("CREATE ROLE deny_r;").unwrap_err().number,
            15247
        );
        sess.execute_batch("REVERT;").unwrap();

        // w_u (db_datawriter) can INSERT, then db_denydatawriter blocks INSERT (229)
        sess.execute_batch("EXECUTE AS USER = 'w_u';").unwrap();
        sess.execute_batch("INSERT INTO dbo.SecData VALUES (2, N'by_w');").unwrap();
        sess.execute_batch("REVERT;").unwrap();
        sess.execute_batch("EXEC sp_addrolemember N'db_denydatawriter', N'w_u';")
            .unwrap();
        sess.execute_batch("EXECUTE AS USER = 'w_u';").unwrap();
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.SecData VALUES (3, N'blocked');")
                .unwrap_err()
                .number,
            229
        );
        sess.execute_batch("REVERT;").unwrap();

        // Clean drop of custom server role
        sess.execute_batch(
            "ALTER SERVER ROLE audit_role DROP MEMBER app_ops;
             DROP SERVER ROLE audit_role;",
        )
        .unwrap();
        let rs_after_drop = first_rs(
            sess.execute_batch("SELECT IS_SRVROLEMEMBER(N'audit_role', N'app_ops');")
                .unwrap(),
        );
        assert_eq!(rs_after_drop.rows[0][0], SqlValue::Null);
    }

    #[test]
    fn multi_object_drop_and_var_only_update() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        // Multi-object DROP TABLE (with FK order reversal) and IF EXISTS
        sess.execute_batch(
            "CREATE TABLE dbo.p1 (id INT PRIMARY KEY);
             CREATE TABLE dbo.c1 (id INT PRIMARY KEY, pid INT REFERENCES dbo.p1(id));
             INSERT INTO dbo.p1 VALUES (1);
             INSERT INTO dbo.c1 VALUES (10, 1);
             DROP TABLE dbo.p1, dbo.c1;
             DROP TABLE IF EXISTS dbo.p1, dbo.c1, dbo.nonexistent_tbl;",
        )
        .unwrap();

        // Multi-object DROP VIEW / PROCEDURE / FUNCTION
        sess.execute_batch(
            "CREATE VIEW dbo.v_a AS SELECT 1 AS a;
             CREATE VIEW dbo.v_b AS SELECT 2 AS b;
             DROP VIEW dbo.v_a, dbo.v_b;",
        )
        .unwrap();
        sess.execute_batch(
            "CREATE PROCEDURE dbo.sp_a AS SELECT 1;
             CREATE PROC dbo.sp_b AS SELECT 2;
             DROP PROC dbo.sp_a, dbo.sp_b;",
        )
        .unwrap();
        sess.execute_batch(
            "CREATE FUNCTION dbo.fn_a() RETURNS INT AS BEGIN RETURN 1; END;
             CREATE FUNCTION dbo.fn_b() RETURNS INT AS BEGIN RETURN 2; END;
             DROP FUNCTION dbo.fn_a, dbo.fn_b;",
        )
        .unwrap();

        // Var-only UPDATE (empty column assignments, non-empty var_assignments)
        let outs = sess
            .execute_batch(
                "CREATE TABLE dbo.uv (id INT, val NVARCHAR(20));
                 INSERT INTO dbo.uv VALUES (1, N'hello'), (2, N'world');
                 DECLARE @x NVARCHAR(20), @rc INT;
                 UPDATE dbo.uv SET @x = val WHERE id = 2;
                 SET @rc = @@ROWCOUNT;
                 SELECT @x, @rc;",
            )
            .unwrap();
        let rs = outs
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(rs.rows[0][0], SqlValue::String("world".into()));
        assert_eq!(rs.rows[0][1], SqlValue::Int(1));
    }

    #[test]
    fn wave3_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // Currency literal + ::fn_helpcollations + ::isnull + USER + database_principals
        let rs = first_rs(
            sess.execute_batch(
                "DECLARE @u NVARCHAR(30); SET @u = USER;
                 SELECT CONVERT(varchar(20), CAST($23.12 AS MONEY), 2),
                        (SELECT COUNT(*) FROM ::fn_helpcollations() WHERE [Name] = 'SQL_Latin1_General_CP1_CI_AS'),
                        (SELECT * FROM ::isnull(NULL, 0)),
                        USER,
                        @u,
                        (SELECT COUNT(*) FROM database_principals WHERE name = 'dbo');",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0], SqlValue::String("23.12".into()));
        assert_eq!(rs.rows[0][1], SqlValue::Int(1));
        assert_eq!(rs.rows[0][2], SqlValue::Int(0));
        assert_eq!(rs.rows[0][3], SqlValue::String("dbo".into()));
        assert_eq!(rs.rows[0][4], SqlValue::String("dbo".into()));
        assert!(matches!(rs.rows[0][5], SqlValue::Int(n) if n >= 1));

        // DEFAULT USER, CREATE INDEX WITH IGNORE_DUP_KEY, CREATE VIEW/PROC AS (SELECT ...)
        sess.execute_batch(
            "CREATE TABLE dbo.u_def (id INT, usr VARCHAR(30) NOT NULL DEFAULT USER);
             INSERT INTO dbo.u_def (id) VALUES (1);
             CREATE UNIQUE INDEX ix_u_def ON dbo.u_def(id) WITH IGNORE_DUP_KEY;
             CREATE VIEW dbo.v_paren AS (SELECT 42 AS n);
             CREATE PROCEDURE dbo.p_paren AS (SELECT usr FROM dbo.u_def);",
        )
        .unwrap();
        let rs_proc = first_rs(sess.execute_batch("EXEC dbo.p_paren;").unwrap());
        assert_eq!(rs_proc.rows[0][0], SqlValue::String("dbo".into()));

        // Date/DateTime2 empty string + MDY coercion while ISDATE('') == 0
        let rs_dt = first_rs(
            sess.execute_batch(
                "DECLARE @d DATE = '';
                 DECLARE @d2 DATE = '12/01/1999';
                 DECLARE @dt DATETIME2 = '01/02/03';
                 SELECT CAST(@d AS VARCHAR(10)), CAST(@d2 AS VARCHAR(10)), CAST(@dt AS VARCHAR(10)), ISDATE('');",
            )
            .unwrap(),
        );
        assert_eq!(rs_dt.rows[0][0], SqlValue::String("1900-01-01".into()));
        assert_eq!(rs_dt.rows[0][1], SqlValue::String("1999-12-01".into()));
        assert_eq!(rs_dt.rows[0][2], SqlValue::String("2003-01-02".into()));
        assert_eq!(rs_dt.rows[0][3], SqlValue::Int(0));

        // Direct trigger recursion default OFF (2 rows instead of 32)
        sess.execute_batch(
            "CREATE TABLE dbo.t_nr (id INT);
             GO
             CREATE TRIGGER dbo.tr_nr ON dbo.t_nr AFTER INSERT AS
             BEGIN
                 INSERT INTO dbo.t_nr VALUES (2);
             END;
             GO
             INSERT INTO dbo.t_nr VALUES (1);",
        )
        .unwrap();
        let rs_nr = first_rs(sess.execute_batch("SELECT COUNT(*) FROM dbo.t_nr;").unwrap());
        assert_eq!(rs_nr.rows[0][0], SqlValue::Int(2));

        // @@ERROR persisted across parse error batch
        assert!(sess.execute_batch("SELuCT * FROM dbo.t_nr;").is_err());
        let rs_err = first_rs(
            sess.execute_batch("IF @@ERROR > 0 SELECT 1 ELSE SELECT 0;")
                .unwrap(),
        );
        assert_eq!(rs_err.rows[0][0], SqlValue::Int(1));
    }

    #[test]
    fn wave4_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // Multi-suffix collation, DATEDIFF dayofyear/y, single-digit tz offset
        let rs1 = first_rs(
            sess.execute_batch(
                "SELECT N'a' COLLATE Latin1_General_CI_AS_KS_WS,
                        DATEDIFF(dayofyear, '2020-01-01', '2020-01-10'),
                        DATEDIFF(y, '2020-01-01', '2020-01-10'),
                        DAY(CAST('1912-10-25 12:24:32 +10:0' AS DATETIMEOFFSET(6)));",
            )
            .unwrap(),
        );
        assert_eq!(rs1.rows[0][0], SqlValue::String("a".into()));
        assert_eq!(rs1.rows[0][1], SqlValue::Int(9));
        assert_eq!(rs1.rows[0][2], SqlValue::Int(9));
        assert_eq!(rs1.rows[0][3], SqlValue::Int(25));

        // QUOTED_IDENTIFIER OFF + EXEC quoted string arg + ROLLBACK TRAN <outer> / WORK
        sess.execute_batch("SET QUOTED_IDENTIFIER OFF;").unwrap();
        let rs_qi = first_rs(sess.execute_batch("SELECT \"hello\";").unwrap());
        assert_eq!(rs_qi.rows[0][0], SqlValue::String("hello".into()));
        sess.execute_batch("SET QUOTED_IDENTIFIER ON;").unwrap();

        sess.execute_batch(
            "CREATE PROCEDURE dbo.sp_q (@a INT = 0, @b VARCHAR(10)) AS SELECT @a, @b;",
        )
        .unwrap();
        let rs_q = first_rs(sess.execute_batch("EXEC dbo.sp_q @b = \"abcd\", @a = 3;").unwrap());
        assert_eq!(rs_q.rows[0][0], SqlValue::Int(3));
        assert_eq!(rs_q.rows[0][1], SqlValue::String("abcd".into()));

        sess.execute_batch("CREATE TABLE dbo.txw (x INT);").unwrap();
        let rs_tx = first_rs(
            sess.execute_batch(
                "BEGIN TRAN work;
                 INSERT INTO dbo.txw VALUES (1);
                 ROLLBACK TRAN work;
                 BEGIN TRAN;
                 INSERT INTO dbo.txw VALUES (2);
                 ROLLBACK WORK;
                 SELECT @@TRANCOUNT, (SELECT COUNT(*) FROM dbo.txw);",
            )
            .unwrap(),
        );
        assert_eq!(rs_tx.rows[0][0], SqlValue::Int(0));
        assert_eq!(rs_tx.rows[0][1], SqlValue::Int(0));

        // INSTEAD OF INSERT trigger on table with IDENTITY PRIMARY KEY
        sess.execute_batch(
            "CREATE TABLE dbo.iot (c1 INT IDENTITY(1,1) PRIMARY KEY, c2 VARCHAR(20) NOT NULL);
             INSERT INTO dbo.iot (c2) VALUES ('Joe');
             GO
             CREATE TRIGGER dbo.tr_iot ON dbo.iot INSTEAD OF INSERT AS
             BEGIN
                 DECLARE @c2 VARCHAR(20);
                 SELECT @c2 = c2 FROM inserted;
                 INSERT INTO dbo.iot (c2) VALUES (@c2 + '2');
             END;
             GO
             INSERT INTO dbo.iot (c2) VALUES ('Joe');",
        )
        .unwrap();
        let rs_iot = first_rs(
            sess.execute_batch("SELECT c2 FROM dbo.iot ORDER BY c1;")
                .unwrap(),
        );
        assert_eq!(rs_iot.rows.len(), 2);
        assert_eq!(rs_iot.rows[1][0], SqlValue::String("Joe2".into()));

        // sys.database_principals.sid + SUSER_SNAME(sid)
        sess.execute_batch(
            "CREATE LOGIN tester WITH PASSWORD = '12121212';
             CREATE USER test_user FOR LOGIN tester;",
        )
        .unwrap();
        let rs_sid = first_rs(
            sess.execute_batch(
                "SELECT SUSER_SNAME(sid) FROM database_principals WHERE name = 'test_user';",
            )
            .unwrap(),
        );
        assert_eq!(rs_sid.rows[0][0], SqlValue::String("tester".into()));
    }

    #[test]
    fn wave5_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        sess.execute_batch("CREATE VIEW dbo.v_mod AS SELECT 1 AS a;")
            .unwrap();
        let rs = first_rs(
            sess.execute_batch(
                "SELECT NCHAR(0x43), CHAR(0x41), DATENAME(dow, '2020-01-01'),
                        (SELECT TOP 1 uses_ansi_nulls FROM sys.all_sql_modules),
                        (SELECT TOP 1 uses_quoted_identifier FROM sys.all_sql_modules);",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0], SqlValue::String("C".into()));
        assert_eq!(rs.rows[0][1], SqlValue::String("A".into()));
        assert_eq!(rs.rows[0][2], SqlValue::String("Wednesday".into()));
        assert_eq!(rs.rows[0][3], SqlValue::Bit(true));
        assert_eq!(rs.rows[0][4], SqlValue::Bit(true));
    }

    #[test]
    fn wave6_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. Digit-prefixed @var, DECLARE @t AS TABLE (...), INSERT TOP(n)
        let rs = first_rs(
            sess.execute_batch(
                "DECLARE @2551_top_const INT = 2;
                 DECLARE @2551_tbl_var AS TABLE (a VARCHAR(15));
                 INSERT INTO @2551_tbl_var VALUES ('a'), ('b'), ('c'), ('d');
                 INSERT TOP(@2551_top_const) INTO @2551_tbl_var SELECT tbl.a FROM @2551_tbl_var tbl;
                 SELECT COUNT(*) FROM @2551_tbl_var;",
            )
            .unwrap(),
        );
        assert_eq!(rs.rows[0][0], SqlValue::Int(6));

        // 2. Physical table INSERT TOP(2) INTO t SELECT TOP(3)
        sess.execute_batch(
            "CREATE TABLE dbo.w6_t1 (a INT); CREATE TABLE dbo.w6_t2 (a INT);
             INSERT INTO dbo.w6_t1 VALUES (1),(2),(3),(4);
             INSERT TOP(2) INTO dbo.w6_t2 SELECT TOP(3) a FROM dbo.w6_t1 ORDER BY a;",
        )
        .unwrap();
        let rs2 = first_rs(
            sess.execute_batch("SELECT COUNT(*) FROM dbo.w6_t2;")
                .unwrap(),
        );
        assert_eq!(rs2.rows[0][0], SqlValue::Int(2));

        // 3. SELECT TOP (SELECT ...) + validation for NULL / >1 row / >1 col
        let rs3 = first_rs(
            sess.execute_batch(
                "SELECT TOP (SELECT 2) a FROM dbo.w6_t1 ORDER BY a;",
            )
            .unwrap(),
        );
        assert_eq!(rs3.rows.len(), 2);
        assert!(sess
            .execute_batch("SELECT TOP (SELECT NULL) a FROM dbo.w6_t1;")
            .is_err());
        assert_eq!(
            sess.execute_batch("SELECT TOP (SELECT a FROM dbo.w6_t1) a FROM dbo.w6_t1;")
                .unwrap_err()
                .number,
            512
        );
        assert_eq!(
            sess.execute_batch("SELECT TOP (SELECT a, a FROM dbo.w6_t1) a FROM dbo.w6_t1;")
                .unwrap_err()
                .number,
            116
        );

        // 4. INSERT ... SELECT ... INTO rejected
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.w6_t2 SELECT a INTO dbo.w6_t3 FROM dbo.w6_t1;")
                .unwrap_err()
                .number,
            1097
        );

        // 5. Minute-only HH:MM date strings, named months, and sys.databases extended columns
        let rs5 = first_rs(
            sess.execute_batch(
                "SELECT DATEDIFF(hour, '1986-03-03 00:05', '1986-03-01 08:55'),
                        DATEADD(month, 1, '2021-Jan-01'),
                        catalog_collation_type_desc,
                        state_desc,
                        recovery_model_desc
                 FROM sys.databases WHERE name = N'master';",
            )
            .unwrap(),
        );
        assert_eq!(rs5.rows[0][0], SqlValue::Int(-40));
        match &rs5.rows[0][1] {
            SqlValue::DateTime2(dt) => assert_eq!(dt.date().to_string(), "2021-02-01"),
            SqlValue::String(s) => assert!(s.starts_with("2021-02-01"), "unexpected date: {s}"),
            other => panic!("unexpected date value: {other:?}"),
        }
        assert_eq!(rs5.rows[0][2], SqlValue::String("DATABASE_DEFAULT".into()));
        assert_eq!(rs5.rows[0][3], SqlValue::String("ONLINE".into()));
        assert_eq!(rs5.rows[0][4], SqlValue::String("FULL".into()));

        // Invalid partial '2021-1' still rejected
        assert_eq!(
            sess.execute_batch("SELECT DATEADD(month, 1, '2021-1');")
                .unwrap_err()
                .number,
            241
        );
    }

    #[test]
    fn wave7_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. Money / SmallMoney currency symbols, commas, empty string, and bounds
        let rs_m = first_rs(
            sess.execute_batch(
                "CREATE TABLE dbo.w7_money (a SMALLMONEY, b MONEY);
                 INSERT INTO dbo.w7_money VALUES ('$10', '$10'), ('-$214,748.3648', '-$922,337,203,685,477.5808'), ('', '1,234.56');
                 SELECT a, b FROM dbo.w7_money ORDER BY b;",
            )
            .unwrap(),
        );
        assert_eq!(rs_m.rows.len(), 3);
        assert_eq!(rs_m.rows[0][0].to_display_string(), "-214748.3648");
        assert_eq!(rs_m.rows[1][1].to_display_string(), "10.0000");
        assert_eq!(rs_m.rows[2][0].to_display_string(), "0.0000");
        assert_eq!(rs_m.rows[2][1].to_display_string(), "1234.5600");
        assert_eq!(
            sess.execute_batch("SELECT CAST('$922,337,203,685,477.5808' AS MONEY);")
                .unwrap_err()
                .number,
            8115
        );

        // 2. Inline TVF parameter coercion & truncation
        let rs_itvf = first_rs(
            sess.execute_batch(
                "CREATE FUNCTION dbo.w7_itvf (@arg1 VARCHAR) RETURNS TABLE AS RETURN (SELECT @arg1 AS a);
                 GO
                 SELECT * FROM dbo.w7_itvf('babel_1000_varchar');",
            )
            .unwrap(),
        );
        assert_eq!(rs_itvf.rows[0][0], SqlValue::String("b".into()));

        // 3. Binary trailing zero padding equality
        let rs_bin = first_rs(
            sess.execute_batch("SELECT 'match' WHERE 0xAE = 0xAE00;")
                .unwrap(),
        );
        assert_eq!(rs_bin.rows.len(), 1);
        assert_eq!(rs_bin.rows[0][0], SqlValue::String("match".into()));

        // 4. NOT FOR REPLICATION on triggers/constraints & CREATE DATABASE COLLATE
        sess.execute_batch(
            "CREATE TABLE dbo.w7_nfr (id INT IDENTITY(1,1) NOT FOR REPLICATION, x INT CHECK NOT FOR REPLICATION (x > 0));
             GO
             CREATE TRIGGER dbo.tr_w7_nfr ON dbo.w7_nfr AFTER INSERT NOT FOR REPLICATION AS BEGIN PRINT 'ok'; END;
             GO
             CREATE DATABASE w7_db_coll COLLATE SQL_Latin1_General_CP1_CI_AS;",
        )
        .unwrap();

        // 5. Implicit EXEC vs invalid syntax
        assert_eq!(
            sess.execute_batch("glarg buh").unwrap_err().number,
            2812
        );
        assert!(matches!(
            sess.execute_batch("SELuCT * FROM dbo.w7_nfr").unwrap_err().number,
            102 | 156
        ));

        // 6. UNION ... ORDER BY qualified alias u1.c1
        let rs_u = first_rs(
            sess.execute_batch(
                "CREATE TABLE dbo.w7_u1 (c1 INT); CREATE TABLE dbo.w7_u2 (c1 INT);
                 INSERT INTO dbo.w7_u1 VALUES (1), (2);
                 INSERT INTO dbo.w7_u2 VALUES (2), (3);
                 SELECT * FROM dbo.w7_u1 u1, dbo.w7_u2 u2 WHERE u1.c1 = u2.c1
                 UNION
                 SELECT u.c1, u.c1 FROM dbo.w7_u1 u
                 ORDER BY u1.c1;",
            )
            .unwrap(),
        );
        assert_eq!(rs_u.rows.len(), 2);
        assert_eq!(rs_u.rows[0][0], SqlValue::Int(1));
        assert_eq!(rs_u.rows[1][0], SqlValue::Int(2));

        // 7. sys.dm_exec_sessions extended columns + isolation level reflection
        let rs_dm = first_rs(
            sess.execute_batch(
                "SET TRANSACTION ISOLATION LEVEL SNAPSHOT;
                 SELECT language, date_format, date_first, quoted_identifier, transaction_isolation_level
                 FROM sys.dm_exec_sessions WHERE session_id = @@SPID;",
            )
            .unwrap(),
        );
        assert_eq!(rs_dm.rows.len(), 1);
        assert_eq!(rs_dm.rows[0][0], SqlValue::String("us_english".into()));
        assert_eq!(rs_dm.rows[0][1], SqlValue::String("mdy".into()));
        assert_eq!(rs_dm.rows[0][4], SqlValue::SmallInt(5));
    }

    #[test]
    fn wave8_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. Transactional DDL + Msg 3701 on missing DROP PROCEDURE/FUNCTION/VIEW
        sess.execute_batch(
            "BEGIN TRAN;
             GO
             CREATE PROCEDURE dbo.w8_p AS SELECT 1;
             GO
             ROLLBACK;",
        )
        .unwrap();
        let drop_err = sess.execute_batch("DROP PROCEDURE dbo.w8_p;").unwrap_err();
        assert_eq!(drop_err.number, 3701);
        assert!(
            drop_err.message.contains("Cannot drop the procedure"),
            "unexpected Msg 3701 message: {}",
            drop_err.message
        );

        // 2. Statement-terminating Msg 515 inside proc with XACT_ABORT OFF continues vs XACT_ABORT ON rolls back
        sess.execute_batch(
            "CREATE TABLE dbo.w8_nn (c1 INT NOT NULL);
             GO
             CREATE PROCEDURE dbo.w8_eh1 AS
             BEGIN
                 INSERT INTO dbo.w8_nn VALUES (NULL);
                 IF @@ERROR > 0 SELECT 'CONTINUED';
                 SELECT @@TRANCOUNT;
             END;",
        )
        .unwrap();
        let stream_off = sess.execute_batch_stream("BEGIN TRAN; EXEC dbo.w8_eh1;");
        assert!(stream_off.iter().any(|o| matches!(o, ExecOutput::Error(e) if e.number == 515)));
        let rs_vals: Vec<String> = stream_off
            .iter()
            .filter_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs.rows[0][0].to_display_string()),
                _ => None,
            })
            .collect();
        assert_eq!(rs_vals, vec!["CONTINUED".to_string(), "1".to_string()]);
        sess.execute_batch("ROLLBACK; SET XACT_ABORT ON; BEGIN TRAN;").unwrap();
        let stream_on = sess.execute_batch_stream("EXEC dbo.w8_eh1;");
        assert!(stream_on.iter().any(|o| matches!(o, ExecOutput::Error(e) if e.number == 515)));
        let rs_tr = first_rs(sess.execute_batch("SELECT @@TRANCOUNT; SET XACT_ABORT OFF;").unwrap());
        assert_eq!(rs_tr.rows[0][0], SqlValue::Int(0));

        // 3. CREATE SEQUENCE CACHE / NO CACHE + Msg 11706
        let seq_err = sess
            .execute_batch("CREATE SEQUENCE dbo.w8_seq START WITH 1 CACHE 0;")
            .unwrap_err();
        assert_eq!(seq_err.number, 11706);
        sess.execute_batch(
            "CREATE SEQUENCE dbo.w8_seq2 START WITH 5 CACHE 10;
             CREATE SEQUENCE dbo.w8_seq3 START WITH 1 NO CACHE;",
        )
        .unwrap();

        // 4. Live sys.server_principals across databases + ALTER LOGIN ENABLE/DISABLE
        sess.execute_batch(
            "CREATE DATABASE w8_db1;
             GO
             USE w8_db1;
             GO
             CREATE LOGIN w8_login WITH PASSWORD = 'pw1';
             ALTER LOGIN w8_login DISABLE;",
        )
        .unwrap();
        let rs_sp = first_rs(
            sess.execute_batch(
                "SELECT is_disabled, default_database_name FROM sys.server_principals WHERE name = 'w8_login';",
            )
            .unwrap(),
        );
        assert_eq!(rs_sp.rows.len(), 1);
        assert_eq!(rs_sp.rows[0][0], SqlValue::Bit(true));

        // 5. sys.sysindexes heap indid = 0 & sys.partitions columns + 2 rows when nonclustered index exists
        sess.execute_batch(
            "CREATE TABLE dbo.w8_heap (a INT);
             CREATE INDEX ix_w8_heap_a ON dbo.w8_heap (a);",
        )
        .unwrap();
        let rs_idx = first_rs(
            sess.execute_batch(
                "SELECT indid, name FROM sys.sysindexes WHERE id = OBJECT_ID('dbo.w8_heap') ORDER BY indid;",
            )
            .unwrap(),
        );
        assert_eq!(rs_idx.rows.len(), 2);
        assert_eq!(rs_idx.rows[0][0], SqlValue::SmallInt(0));
        assert_eq!(rs_idx.rows[0][1], SqlValue::Null);
        let rs_part = first_rs(
            sess.execute_batch(
                "SELECT index_id, hobt_id, filestream_filegroup_id, data_compression, data_compression_desc
                 FROM sys.partitions WHERE object_id = OBJECT_ID('dbo.w8_heap') ORDER BY index_id;",
            )
            .unwrap(),
        );
        assert_eq!(rs_part.rows.len(), 2);
        assert_eq!(rs_part.rows[0][4], SqlValue::String("NONE".into()));

        // 6. DATETIME 1/300s rounding, DATETIME2(p)/DATETIMEOFFSET(p) scale, DATETIMEOFFSET year bounds
        let rs_dt = first_rs(
            sess.execute_batch(
                "CREATE TABLE dbo.w8_dt (a DATETIME, b DATETIMEOFFSET(2), c DATETIME2(2));
                 INSERT INTO dbo.w8_dt VALUES ('2000-02-28 23:59:59.989', '2030-05-06 13:59:29.123456 -08:00', '2030-05-06 13:59:29.126');
                 INSERT INTO dbo.w8_dt VALUES ('2000-02-28 23:59:59.999', '2030-05-06 13:59:29.120 -08:00', '2030-05-06 13:59:29.123');
                 SELECT CAST(a AS NVARCHAR(30)), CAST(b AS NVARCHAR(40)), CAST(c AS NVARCHAR(30)) FROM dbo.w8_dt;",
            )
            .unwrap(),
        );
        assert_eq!(rs_dt.rows[0][0], SqlValue::String("2000-02-28 23:59:59.990".into()));
        assert_eq!(rs_dt.rows[1][0], SqlValue::String("2000-02-29 00:00:00.000".into()));
        assert_eq!(rs_dt.rows[0][1], SqlValue::String("2030-05-06 13:59:29.12 -08:00".into()));
        assert_eq!(rs_dt.rows[0][2], SqlValue::String("2030-05-06 13:59:29.13".into()));
        assert!(sess.execute_batch("INSERT INTO dbo.w8_dt (b) VALUES ('10000-01-01 00:00:00 +00:00');").is_err());

        // 7. sp_stored_procedures qualifier & fusepattern & ;0/;1 & PROCEDURE_TYPE = 2
        let qual_err = sess
            .execute_batch("EXEC sp_stored_procedures @sp_qualifier = N'nonexistent_db';")
            .unwrap_err();
        assert_eq!(qual_err.number, 15250);
        sess.execute_batch("CREATE FUNCTION dbo.w8_fn() RETURNS INT AS BEGIN RETURN 1; END;")
            .unwrap();
        let rs_sp_fn = first_rs(
            sess.execute_batch("EXEC sp_stored_procedures @sp_name = N'w8_fn', @fusepattern = 0;")
                .unwrap(),
        );
        assert_eq!(rs_sp_fn.rows.len(), 1);
        assert_eq!(rs_sp_fn.rows[0][2], SqlValue::String("w8_fn;0".into()));
        assert_eq!(rs_sp_fn.rows[0][7], SqlValue::SmallInt(2));
    }

    #[test]
    fn wave9_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let first_rs = |outs: Vec<ExecOutput>| {
            outs.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. Cross-DB 3-part system views (BABEL-2349)
        sess.execute_batch(
            "CREATE TABLE dbo.w9_t1 (a INT);
             CREATE INDEX ix_w9_t1 ON dbo.w9_t1(a);
             CREATE DATABASE w9_db1;",
        )
        .unwrap();
        let rs_local = first_rs(
            sess.execute_batch("SELECT COUNT(*) FROM sys.sysindexes WHERE id = OBJECT_ID('dbo.w9_t1');")
                .unwrap(),
        );
        assert_eq!(rs_local.rows[0][0], SqlValue::Int(2));
        let rs_cross = first_rs(
            sess.execute_batch(
                "SELECT COUNT(*) FROM w9_db1.sys.sysindexes WHERE id = OBJECT_ID('dbo.w9_t1');",
            )
            .unwrap(),
        );
        assert_eq!(rs_cross.rows[0][0], SqlValue::Int(0));
        let rs_cross_dbo = first_rs(
            sess.execute_batch(
                "SELECT COUNT(*) FROM w9_db1.dbo.sysindexes WHERE id = OBJECT_ID('dbo.w9_t1');",
            )
            .unwrap(),
        );
        assert_eq!(rs_cross_dbo.rows[0][0], SqlValue::Int(0));

        // 2. DATETIME2/DATETIMEOFFSET year-9999 scale clamp & %Y.%m.%d dates
        let rs_dt = first_rs(
            sess.execute_batch(
                "SELECT CAST(CAST('9999-12-31 23:59:59.999999' AS DATETIME2(4)) AS NVARCHAR(40)),
                        CAST(CAST('1234-12-31 23:59:59.999999' AS DATETIME2(4)) AS NVARCHAR(40)),
                        CONVERT(DATETIME, '2021.12.30');",
            )
            .unwrap(),
        );
        assert_eq!(rs_dt.rows[0][0], SqlValue::String("9999-12-31 23:59:59.9999".into()));
        assert_eq!(rs_dt.rows[0][1], SqlValue::String("1235-01-01 00:00:00.0000".into()));
        assert!(rs_dt.rows[0][2].to_display_string().starts_with("2021-12-30"));

        // 3. CREATE SCHEMA ... AUTHORIZATION & proc/func NULL parameter modifier
        sess.execute_batch(
            "CREATE SCHEMA w9_sch AUTHORIZATION guest;
             GO
             CREATE SCHEMA AUTHORIZATION w9_auth_sch;
             GO
             CREATE PROCEDURE dbo.w9_p (@p INT NULL, @v VARCHAR(10) VARYING NOT NULL = 'x') AS SELECT @p, @v;",
        )
        .unwrap();

        // 4. ALTER TABLE ENABLE/DISABLE TRIGGER + Msg 1034 duplicate trigger event
        sess.execute_batch(
            "CREATE TRIGGER dbo.tr_w9 ON dbo.w9_t1 AFTER INSERT AS BEGIN SELECT 1; END;
             GO
             ALTER TABLE dbo.w9_t1 DISABLE TRIGGER tr_w9;
             ALTER TABLE dbo.w9_t1 ENABLE TRIGGER ALL;",
        )
        .unwrap();
        assert!(
            sess.execute_batch("ALTER TABLE dbo.w9_t1 DISABLE TRIGGER NonExisting;")
                .is_err()
        );
        assert_eq!(
            sess.execute_batch("CREATE TRIGGER dbo.tr_dup ON dbo.w9_t1 FOR UPDATE, UPDATE AS SELECT 1;")
                .unwrap_err()
                .number,
            1034
        );

        // 5. Sequence validations (11700, 11701, 11703) & negative window frame bound (102)
        assert_eq!(
            sess.execute_batch("CREATE SEQUENCE dbo.w9_s0 INCREMENT BY 0;")
                .unwrap_err()
                .number,
            11700
        );
        assert_eq!(
            sess.execute_batch("CREATE SEQUENCE dbo.w9_s1 MINVALUE 10 MAXVALUE 5;")
                .unwrap_err()
                .number,
            11701
        );
        assert_eq!(
            sess.execute_batch("CREATE SEQUENCE dbo.w9_s2 START WITH 20 MINVALUE 1 MAXVALUE 10;")
                .unwrap_err()
                .number,
            11703
        );
        assert_eq!(
            sess.execute_batch(
                "SELECT SUM(a) OVER (ORDER BY a ROWS BETWEEN -1 PRECEDING AND 1 FOLLOWING) FROM dbo.w9_t1;"
            )
            .unwrap_err()
            .number,
            102
        );
    }

    #[test]
    fn wave10_babelfish_tsql_compat() {
        use pockettsql_types::SqlType;
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. Non-IDENTITY INT PRIMARY KEY & UDDT NOT NULL reject NULL with Msg 515
        sess.execute_batch(
            "CREATE TYPE dbo.w10_nn FROM nchar(10) NOT NULL;
             CREATE TABLE dbo.w10_pk (c INT PRIMARY KEY, u dbo.w10_nn);",
        )
        .unwrap();
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.w10_pk VALUES (NULL, N'ok');")
                .unwrap_err()
                .number,
            515
        );
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.w10_pk VALUES (1, NULL);")
                .unwrap_err()
                .number,
            515
        );

        // 2. TINYINT / SMALLINT / INT overflow (Msg 220) on DML and variable coercion
        sess.execute_batch("CREATE TABLE dbo.w10_ti (a TINYINT, b SMALLINT, c INT);")
            .unwrap();
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.w10_ti VALUES (256, 1, 1);")
                .unwrap_err()
                .number,
            220
        );
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.w10_ti VALUES (1, 40000, 1);")
                .unwrap_err()
                .number,
            220
        );
        assert_eq!(
            sess.execute_batch("DECLARE @t TINYINT = 1000;")
                .unwrap_err()
                .number,
            220
        );

        // 3. BINARY(5) int left-padding, string/blob right-padding, and truncation (Msg 2628)
        sess.execute_batch(
            "CREATE TABLE dbo.w10_bin (a BINARY(5), b VARBINARY(5));
             INSERT INTO dbo.w10_bin VALUES (1234, 0x3132);",
        )
        .unwrap();
        let rs_bin = first_rs(sess.execute_batch("SELECT a, b FROM dbo.w10_bin;").unwrap());
        assert_eq!(
            rs_bin.rows[0],
            vec![
                SqlValue::Binary(vec![0x00, 0x00, 0x00, 0x04, 0xD2]),
                SqlValue::Binary(vec![0x31, 0x32]),
            ]
        );
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.w10_bin VALUES (0x010203040506, 0x01);")
                .unwrap_err()
                .number,
            2628
        );

        // 4. UNIQUEIDENTIFIER 36-char truncation
        sess.execute_batch(
            "CREATE TABLE dbo.w10_guid (id UNIQUEIDENTIFIER);
             INSERT INTO dbo.w10_guid VALUES ('51f178a6-53c7-472c-9be1-1c08942342d7thisIsTooLong');",
        )
        .unwrap();
        let rs_guid = first_rs(sess.execute_batch("SELECT id FROM dbo.w10_guid;").unwrap());
        assert_eq!(
            rs_guid.rows[0][0].to_display_string(),
            "51F178A6-53C7-472C-9BE1-1C08942342D7"
        );

        // 5. DATETIME2(6) sub-millisecond parameter round-trip
        sess.execute_batch("CREATE TABLE dbo.w10_dt2 (d DATETIME2(6));")
            .unwrap();
        sess.execute_rpc(RpcCall {
            proc_name: "sys.sp_executesql".into(),
            proc_id: None,
            params: vec![
                RpcParam::simple(
                    Some("@statement".into()),
                    SqlValue::String("INSERT INTO dbo.w10_dt2 VALUES (@d);".into()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(
                    Some("@params".into()),
                    SqlValue::String("@d DATETIME2(6)".into()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(
                    Some("@d".into()),
                    SqlValue::DateTime2(
                        chrono::NaiveDateTime::parse_from_str(
                            "2016-10-23 12:45:37.123456",
                            "%Y-%m-%d %H:%M:%S%.f",
                        )
                        .unwrap(),
                    ),
                    SqlType::DateTime2(6),
                    false,
                ),
            ],
        })
        .unwrap();
        let rs_dt = first_rs(sess.execute_batch("SELECT d FROM dbo.w10_dt2;").unwrap());
        assert_eq!(
            rs_dt.rows[0][0].to_display_string(),
            "2016-10-23 12:45:37.123456"
        );

        // 6. CREATE VIEW with CTE & WITH CHECK OPTION
        sess.execute_batch(
            "CREATE VIEW dbo.w10_view WITH VIEW_METADATA AS WITH c AS (SELECT 42 AS v) SELECT v FROM c;
             CREATE VIEW dbo.w10_check_v AS SELECT a FROM dbo.w10_ti WHERE a < 10 WITH CHECK OPTION;",
        )
        .unwrap();
        let rs_view = first_rs(sess.execute_batch("SELECT v FROM dbo.w10_view;").unwrap());
        assert_eq!(rs_view.rows[0][0], SqlValue::Int(42));

        // 7. Variable assignment with UNION/INTERSECT/EXCEPT rejects with Msg 10734
        assert_eq!(
            sess.execute_batch("DECLARE @x INT; SELECT @x = 1 UNION ALL SELECT 1;")
                .unwrap_err()
                .number,
            10734
        );
        assert_eq!(
            sess.execute_batch("DECLARE @x INT; SELECT 1 UNION ALL SELECT @x = 2;")
                .unwrap_err()
                .number,
            10734
        );

        // 8. sys.dm_os_host_info returns 6 columns
        let rs_host = first_rs(sess.execute_batch("SELECT * FROM sys.dm_os_host_info;").unwrap());
        assert_eq!(rs_host.rows[0].len(), 6);
    }

    #[test]
    fn wave11_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. PK/UNIQUE WITH (...) ON [PRIMARY] and TEXTIMAGE_ON [PRIMARY]
        sess.execute_batch(
            "CREATE TABLE dbo.w11_tbl (
                 a INT NOT NULL,
                 b INT NOT NULL,
                 c NVARCHAR(MAX),
                 PRIMARY KEY CLUSTERED (a ASC, b ASC) WITH (PAD_INDEX = OFF, ALLOW_ROW_LOCKS = ON) ON [PRIMARY]
             ) ON [PRIMARY] TEXTIMAGE_ON [PRIMARY];
             INSERT INTO dbo.w11_tbl VALUES (1, 2, N'ok');",
        )
        .unwrap();

        // 2. CREATE LOGIN variants
        sess.execute_batch(
            "CREATE LOGIN w11_r1 WITH PASSWORD = 'abc' MUST_CHANGE, CHECK_EXPIRATION = ON;
             GO
             CREATE LOGIN w11_r2 WITH PASSWORD = 0x789DEF HASHED MUST_CHANGE, DEFAULT_LANGUAGE = english;
             GO
             CREATE LOGIN w11_r3 FROM WINDOWS;
             GO
             CREATE LOGIN w11_r4 FROM CERTIFICATE w11_cert;
             GO
             CREATE LOGIN w11_r5 WITH PASSWORD = 'xyz', SID = 0x123ABC;",
        )
        .unwrap();

        // 3. Unicode SQL Server currency symbols in parse_money
        let rs_m = first_rs(
            sess.execute_batch(
                "SELECT CAST(N'৲10056367,098.23' AS MONEY),
                        CAST(N'฿1043,79,123' AS MONEY),
                        CAST(N'₩104320.123' AS MONEY),
                        CAST(N'￥10032.123' AS MONEY);",
            )
            .unwrap(),
        );
        assert_eq!(rs_m.rows[0][0].to_display_string(), "10056367098.2300");
        assert_eq!(rs_m.rows[0][1].to_display_string(), "104379123.0000");
        assert_eq!(rs_m.rows[0][2].to_display_string(), "104320.1230");
        assert_eq!(rs_m.rows[0][3].to_display_string(), "10032.1230");

        // 4. UNION ORDER BY first-branch alias vs invalid second-branch qualifier (Msg 207)
        sess.execute_batch(
            "CREATE TABLE dbo.w11_u1 (c1 INT);
             CREATE TABLE dbo.w11_u2 (c2 INT);
             INSERT INTO dbo.w11_u1 VALUES (2);
             INSERT INTO dbo.w11_u2 VALUES (1);",
        )
        .unwrap();
        let rs_u = first_rs(
            sess.execute_batch(
                "SELECT u.c1 FROM dbo.w11_u1 u UNION SELECT c2 FROM dbo.w11_u2 ORDER BY u.c1;",
            )
            .unwrap(),
        );
        assert_eq!(rs_u.rows.len(), 2);
        assert_eq!(
            sess.execute_batch(
                "SELECT c1 FROM dbo.w11_u1 UNION SELECT c2 FROM dbo.w11_u2 ORDER BY w11_u2.c2;",
            )
            .unwrap_err()
            .number,
            207
        );
    }

    #[test]
    fn wave12_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let eng = Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. 24-column sp_describe_undeclared_parameters with real table column inference
        sess.execute_batch(
            "CREATE TABLE dbo.w12_t (id INT, a MONEY, b DATETIME);",
        )
        .unwrap();
        let rs_desc = first_rs(
            sess.execute_batch(
                "EXEC sp_describe_undeclared_parameters N'INSERT INTO dbo.w12_t(id, a, b) VALUES (@P1, @P2, @P3)';",
            )
            .unwrap(),
        );
        assert_eq!(rs_desc.columns.len(), 24);
        assert_eq!(rs_desc.rows.len(), 3);
        assert_eq!(rs_desc.rows[0][3], SqlValue::String("int".into()));
        assert_eq!(rs_desc.rows[0][22], SqlValue::Int(38));
        assert_eq!(rs_desc.rows[1][3], SqlValue::String("money".into()));
        assert_eq!(rs_desc.rows[1][22], SqlValue::Int(110));
        assert_eq!(rs_desc.rows[2][3], SqlValue::String("datetime".into()));
        assert_eq!(rs_desc.rows[2][22], SqlValue::Int(111));

        // 2. Exact decimal/numeric/money modulo (%)
        let rs_mod = first_rs(
            sess.execute_batch(
                "SELECT CAST(23 AS INT) % CAST(10.00 AS NUMERIC(10,2)),
                        CAST(2.3 AS NUMERIC(20,9)) % CAST(10 AS INT);",
            )
            .unwrap(),
        );
        assert_eq!(rs_mod.rows[0][0].to_display_string(), "3.00");
        assert_eq!(rs_mod.rows[0][1].to_display_string(), "2.300000000");

        // 3. OFFSET as unquoted column name & alias inside CREATE VIEW
        sess.execute_batch(
            "CREATE TABLE dbo.w12_do (offset INT);
             INSERT INTO dbo.w12_do VALUES (1);
             GO
             CREATE VIEW dbo.w12_v AS SELECT do.offset offset FROM dbo.w12_do do WHERE offset = 1;",
        )
        .unwrap();
        let rs_v = first_rs(sess.execute_batch("SELECT offset FROM dbo.w12_v;").unwrap());
        assert_eq!(rs_v.rows[0][0], SqlValue::Int(1));

        // 4. DEFAULT keyword in scalar UDF arguments
        sess.execute_batch(
            "CREATE FUNCTION dbo.w12_add(@a INT, @b INT = 5) RETURNS INT AS BEGIN RETURN @a + @b; END;",
        )
        .unwrap();
        let rs_udf = first_rs(
            sess.execute_batch("SELECT dbo.w12_add(10, DEFAULT);").unwrap(),
        );
        assert_eq!(rs_udf.rows[0][0], SqlValue::Int(15));

        // 5. 3-part qualified ORDER BY on UNION + second-branch rejection
        sess.execute_batch(
            "CREATE TABLE dbo.w12_u1 (c1 INT);
             CREATE TABLE dbo.w12_u2 (c2 INT);
             INSERT INTO dbo.w12_u1 VALUES (2);
             INSERT INTO dbo.w12_u2 VALUES (1);",
        )
        .unwrap();
        let rs_u = first_rs(
            sess.execute_batch(
                "SELECT c1 FROM dbo.w12_u1 UNION SELECT c2 FROM dbo.w12_u2 ORDER BY dbo.w12_u1.c1;",
            )
            .unwrap(),
        );
        assert_eq!(rs_u.rows.len(), 2);
        assert_eq!(
            sess.execute_batch(
                "SELECT c1 FROM dbo.w12_u1 UNION SELECT c2 FROM dbo.w12_u2 ORDER BY dbo.w12_u2.c2;",
            )
            .unwrap_err()
            .number,
            207
        );
    }

    #[test]
    fn wave13_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. Parse/compile errors do NOT honor SET XACT_ABORT ON (transaction stays open)
        sess.execute_batch(
            "CREATE TABLE dbo.w13_t (c1 INT);
             SET XACT_ABORT ON;
             BEGIN TRAN;",
        )
        .unwrap();
        assert_eq!(
            sess.execute_batch(
                "CREATE TRIGGER dbo.w13_tr ON dbo.w13_t FOR UPDATE, UPDATE AS SELECT 1;",
            )
            .unwrap_err()
            .number,
            1034
        );
        let rs_tc = first_rs(sess.execute_batch("SELECT @@TRANCOUNT;").unwrap());
        assert_eq!(rs_tc.rows[0][0], SqlValue::Int(1));
        sess.execute_batch("ROLLBACK TRAN; SET XACT_ABORT OFF;").unwrap();

        // 2. master/msdb default ALLOW_SNAPSHOT_ISOLATION = ON; user DB defaults OFF (Msg 3952)
        sess.execute_batch(
            "SET TRANSACTION ISOLATION LEVEL SNAPSHOT;
             BEGIN TRAN;
             SELECT 1 AS ok;
             COMMIT TRAN;",
        )
        .unwrap();
        sess.execute_batch(
            "CREATE DATABASE w13_userdb CONTAINMENT = NONE ON PRIMARY (NAME = 'X') LOG ON (NAME = 'Y') WITH DB_CHAINING OFF;",
        )
        .unwrap();
        let mut user_sess = engine.open_session("w13_userdb", "sa").unwrap();
        user_sess
            .execute_batch("SET TRANSACTION ISOLATION LEVEL SNAPSHOT;")
            .unwrap();
        assert_eq!(
            user_sess.execute_batch("BEGIN TRAN;").unwrap_err().number,
            3952
        );
        user_sess
            .execute_batch(
                "ALTER DATABASE w13_userdb SET ALLOW_SNAPSHOT_ISOLATION ON;
                 BEGIN TRAN; SELECT 1 AS ok; COMMIT TRAN;",
            )
            .unwrap();

        // 3. ALTER TABLE ... ALTER COLUMN existing-row range checks (Msg 517 / Msg 220)
        sess.execute_batch(
            "CREATE TABLE dbo.w13_dt (a DATE);
             INSERT INTO dbo.w13_dt VALUES ('2000-12-13'), ('0001-01-01'), (NULL);",
        )
        .unwrap();
        assert_eq!(
            sess.execute_batch("ALTER TABLE dbo.w13_dt ALTER COLUMN a DATETIME;")
                .unwrap_err()
                .number,
            517
        );
        sess.execute_batch(
            "CREATE TABLE dbo.w13_nums (v INT);
             INSERT INTO dbo.w13_nums VALUES (10), (1000);",
        )
        .unwrap();
        assert_eq!(
            sess.execute_batch("ALTER TABLE dbo.w13_nums ALTER COLUMN v TINYINT;")
                .unwrap_err()
                .number,
            220
        );

        // 4. Flexible SQL Server datetime formats & 2049 2-digit year cutoff
        let rs_dt = first_rs(
            sess.execute_batch(
                "SELECT CAST('' AS DATETIME),
                        CAST('3-2-4' AS DATETIME),
                        CAST('3   -  12 -   2024' AS DATETIME),
                        CAST('3.12.24 2:30PM' AS DATETIME),
                        CAST('01/01/50' AS DATE),
                        CAST('01/01/49' AS DATE),
                        CAST('Apr12, 24 14:30' AS DATETIME);",
            )
            .unwrap(),
        );
        assert_eq!(
            rs_dt.rows[0][0].to_display_string(),
            "1900-01-01 00:00:00"
        );
        assert_eq!(
            rs_dt.rows[0][1].to_display_string(),
            "2004-03-02 00:00:00"
        );
        assert_eq!(
            rs_dt.rows[0][2].to_display_string(),
            "2024-03-12 00:00:00"
        );
        assert_eq!(
            rs_dt.rows[0][3].to_display_string(),
            "2024-03-12 14:30:00"
        );
        assert_eq!(rs_dt.rows[0][4].to_display_string(), "1950-01-01");
        assert_eq!(rs_dt.rows[0][5].to_display_string(), "2049-01-01");
        assert_eq!(
            rs_dt.rows[0][6].to_display_string(),
            "2024-04-12 14:30:00"
        );

        // 5. DML OUTPUT expressions & subquery DELETE target + multi-table UPDATE JOIN target
        let rs_out = first_rs(
            sess.execute_batch(
                "CREATE TABLE dbo.w13_o1 (num INT, word VARCHAR(20));
                 CREATE TABLE dbo.w13_o2 (num INT);
                 INSERT INTO dbo.w13_o1 OUTPUT inserted.num + 2 VALUES (1, 'one'), (2, 'two');",
            )
            .unwrap(),
        );
        assert_eq!(rs_out.rows[0][0], SqlValue::Int(3));
        assert_eq!(rs_out.rows[1][0], SqlValue::Int(4));
        sess.execute_batch(
            "DELETE dbo.w13_o1
             OUTPUT deleted.num INTO dbo.w13_o2
             FROM (SELECT TOP (1) * FROM dbo.w13_o1 ORDER BY num ASC) AS x
             WHERE dbo.w13_o1.num = x.num;",
        )
        .unwrap();
        let rs_o2 = first_rs(sess.execute_batch("SELECT num FROM dbo.w13_o2;").unwrap());
        assert_eq!(rs_o2.rows, vec![vec![SqlValue::Int(1)]]);
    }

    #[test]
    fn wave14_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. DECIMAL(15,3) INSERT rounding & overflow
        sess.execute_batch(
            "CREATE TABLE dbo.w14_num (in4 NUMERIC(24,2), in5 NUMERIC(15,3));
             INSERT INTO dbo.w14_num VALUES (232.79, 345.2345);",
        )
        .unwrap();
        let rs_num = first_rs(
            sess.execute_batch("SELECT in5, in4 * in5 FROM dbo.w14_num;")
                .unwrap(),
        );
        assert_eq!(rs_num.rows[0][0].to_display_string(), "345.235");
        assert_eq!(rs_num.rows[0][1].to_display_string(), "80367.25565");
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.w14_num VALUES (1, 10000000000000);")
                .unwrap_err()
                .number,
            8115
        );

        // 2. SMALLDATETIME rounding & sys.columns system_type_id = 58
        sess.execute_batch(
            "CREATE TABLE dbo.w14_sdt (a SMALLDATETIME, b SMALLMONEY);
             INSERT INTO dbo.w14_sdt VALUES ('2000-12-13 12:58:23', 214748.3647), ('2000-12-13 12:58:31', -214748.3648);",
        )
        .unwrap();
        let rs_sdt = first_rs(
            sess.execute_batch("SELECT a, b FROM dbo.w14_sdt ORDER BY a;")
                .unwrap(),
        );
        assert_eq!(
            rs_sdt.rows[0][0].to_display_string(),
            "2000-12-13 12:58:00"
        );
        assert_eq!(
            rs_sdt.rows[1][0].to_display_string(),
            "2000-12-13 12:59:00"
        );
        assert_eq!(rs_sdt.rows[0][1].to_display_string(), "214748.3647");
        assert_eq!(rs_sdt.rows[1][1].to_display_string(), "-214748.3648");
        assert_eq!(
            sess.execute_batch("INSERT INTO dbo.w14_sdt VALUES ('2000-01-01', 214748.3648);")
                .unwrap_err()
                .number,
            8115
        );
        let rs_ids = first_rs(
            sess.execute_batch(
                "SELECT system_type_id FROM sys.columns WHERE object_id = OBJECT_ID('dbo.w14_sdt') ORDER BY column_id;",
            )
            .unwrap(),
        );
        assert_eq!(rs_ids.rows[0][0], SqlValue::TinyInt(58));
        assert_eq!(rs_ids.rows[1][0], SqlValue::TinyInt(122));

        // 3. sys.views with_check_option & sys.parameters is_cursor_ref/is_readonly + CREATE FUNCTION READONLY
        sess.execute_batch(
            "CREATE TABLE dbo.w14_t (x INT);
             GO
             CREATE VIEW dbo.w14_v1 AS SELECT x FROM dbo.w14_t WHERE x > 0 WITH CHECK OPTION;
             GO
             CREATE VIEW dbo.w14_v2 AS SELECT x FROM dbo.w14_t;
             GO
             CREATE TYPE dbo.w14_tvp AS TABLE (x INT);
             GO
             CREATE FUNCTION dbo.w14_fn (@p INT = 1, @tvp dbo.w14_tvp READONLY) RETURNS INT AS BEGIN RETURN @p; END;",
        )
        .unwrap();
        let rs_views = first_rs(
            sess.execute_batch(
                "SELECT name, with_check_option FROM sys.views WHERE name IN ('w14_v1', 'w14_v2') ORDER BY name;",
            )
            .unwrap(),
        );
        assert_eq!(rs_views.rows[0][1], SqlValue::Bit(true));
        assert_eq!(rs_views.rows[1][1], SqlValue::Bit(false));
        let rs_params = first_rs(
            sess.execute_batch(
                "SELECT parameter_id, is_cursor_ref, is_readonly, is_nullable FROM sys.all_parameters WHERE object_id = OBJECT_ID('dbo.w14_fn') ORDER BY parameter_id;",
            )
            .unwrap(),
        );
        assert_eq!(rs_params.rows.len(), 3);
        assert_eq!(rs_params.rows[0][0], SqlValue::Int(0));
        assert_eq!(rs_params.rows[1][1], SqlValue::Bit(false));
        assert_eq!(rs_params.rows[1][2], SqlValue::Bit(false));
        assert_eq!(rs_params.rows[1][3], SqlValue::Bit(true));
        assert_eq!(rs_params.rows[2][2], SqlValue::Bit(true));
    }

    #[test]
    fn wave15_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. round_smalldatetime boundary: 29.998 rounds down, 29.999 rounds up
        let rs_sdt = first_rs(
            sess.execute_batch(
                "SELECT CAST('2000-02-28 23:45:29.998' AS SMALLDATETIME),
                        CAST('2000-02-28 23:45:29.999' AS SMALLDATETIME);",
            )
            .unwrap(),
        );
        assert_eq!(
            rs_sdt.rows[0][0].to_display_string(),
            "2000-02-28 23:45:00"
        );
        assert_eq!(
            rs_sdt.rows[0][1].to_display_string(),
            "2000-02-28 23:46:00"
        );

        // 2. Inline TVF with CTE + TOP referencing function parameters
        sess.execute_batch(
            "CREATE FUNCTION dbo.w15_itvf (@n INT, @needle VARCHAR(20))
             RETURNS TABLE AS RETURN (
                 WITH cte AS (SELECT TOP (@n) @needle AS val)
                 SELECT val FROM cte
             );",
        )
        .unwrap();
        let rs_itvf = first_rs(
            sess.execute_batch("SELECT val FROM dbo.w15_itvf(1, 'ok');")
                .unwrap(),
        );
        assert_eq!(rs_itvf.rows, vec![vec![SqlValue::String("ok".into())]]);

        // 3. SQL Server parse_money rules
        let rs_mon = first_rs(
            sess.execute_batch(
                "SELECT CAST('$ ' AS MONEY), CAST('$.' AS MONEY), CAST('$ - .99' AS MONEY);",
            )
            .unwrap(),
        );
        assert_eq!(rs_mon.rows[0][0].to_display_string(), "0.0000");
        assert_eq!(rs_mon.rows[0][1].to_display_string(), "0.0000");
        assert_eq!(rs_mon.rows[0][2].to_display_string(), "-0.9900");
        for bad_sql in [
            "SELECT CAST('$.  100' AS MONEY);",
            "SELECT CAST('$1.23E+10' AS MONEY);",
            "SELECT CAST('₽100' AS MONEY);",
            "SELECT CAST('₿100' AS MONEY);",
            "SELECT CAST('₸100' AS MONEY);",
        ] {
            assert_eq!(
                sess.execute_batch(bad_sql).unwrap_err().number,
                293,
                "expected Msg 293 for {bad_sql}"
            );
        }

        // 4. Stored procedure @@TRANCOUNT mismatch raises Msg 266 without rolling back open txn
        sess.execute_batch(
            "CREATE TABLE dbo.w15_tx (v INT);
             GO
             CREATE PROCEDURE dbo.w15_begin_only AS
             BEGIN
                 BEGIN TRAN;
                 INSERT INTO dbo.w15_tx VALUES (42);
             END;",
        )
        .unwrap();
        let tx_out = sess
            .execute_batch("EXEC dbo.w15_begin_only; SELECT @@TRANCOUNT;")
            .unwrap();
        assert!(
            tx_out
                .iter()
                .any(|o| matches!(o, ExecOutput::Error(e) if e.number == 266)),
            "expected Msg 266 in batch outputs, got {tx_out:?}"
        );
        let tc_rs = tx_out
            .into_iter()
            .rev()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(tc_rs.rows[0][0], SqlValue::Int(1));
        sess.execute_batch("COMMIT TRAN;").unwrap();
        let final_tx = first_rs(sess.execute_batch("SELECT v FROM dbo.w15_tx;").unwrap());
        assert_eq!(final_tx.rows, vec![vec![SqlValue::Int(42)]]);

        // 5. sys.all_parameters metadata + 39-col sp_describe_first_result_set
        sess.execute_batch(
            "CREATE TYPE dbo.w15_tvp AS TABLE (id INT);
             GO
             CREATE FUNCTION dbo.w15_scal (@a INT, @v VARCHAR(MAX)) RETURNS NUMERIC(10,2) AS BEGIN RETURN 1.5; END;
             GO
             CREATE PROCEDURE dbo.w15_proc (@a INT, @t dbo.w15_tvp READONLY) AS SELECT @a;",
        )
        .unwrap();
        let rs_ap = first_rs(
            sess.execute_batch(
                "SELECT parameter_id, name, max_length, precision, scale, is_output, is_readonly
                 FROM sys.all_parameters
                 WHERE object_id = OBJECT_ID('dbo.w15_scal')
                 ORDER BY parameter_id;",
            )
            .unwrap(),
        );
        assert_eq!(rs_ap.rows.len(), 3);
        assert_eq!(rs_ap.rows[0][0], SqlValue::Int(0));
        assert_eq!(rs_ap.rows[0][3], SqlValue::TinyInt(10));
        assert_eq!(rs_ap.rows[0][4], SqlValue::TinyInt(2));
        assert_eq!(rs_ap.rows[0][5], SqlValue::Bit(true));
        assert_eq!(rs_ap.rows[1][2], SqlValue::SmallInt(4));
        assert_eq!(rs_ap.rows[1][3], SqlValue::TinyInt(10));
        assert_eq!(rs_ap.rows[2][2], SqlValue::SmallInt(-1));

        let rs_pp = first_rs(
            sess.execute_batch(
                "SELECT parameter_id, is_readonly FROM sys.all_parameters WHERE object_id = OBJECT_ID('dbo.w15_proc') ORDER BY parameter_id;",
            )
            .unwrap(),
        );
        assert_eq!(rs_pp.rows[0][1], SqlValue::Bit(false));
        assert_eq!(rs_pp.rows[1][1], SqlValue::Bit(true));

        let rs_desc = first_rs(
            sess.execute_batch(
                "EXEC sp_describe_first_result_set N'SELECT CAST(1 AS INT) AS a, CAST(''x'' AS NVARCHAR(10)) AS b';",
            )
            .unwrap(),
        );
        assert_eq!(rs_desc.columns.len(), 39);
        assert_eq!(rs_desc.rows[0][7], SqlValue::TinyInt(10));
        assert_eq!(rs_desc.rows[1][9], SqlValue::String("SQL_Latin1_General_CP1_CI_AS".into()));
    }

    #[test]
    fn wave16_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. JSON_QUERY 1-arg default '$', JSON_MODIFY lax/strict/append, FOR JSON ROOT+WITHOUT_ARRAY_WRAPPER
        let rs_json = first_rs(
            sess.execute_batch(
                "SELECT JSON_QUERY(N'{\"a\":1,\"arr\":[10]}'),
                        JSON_MODIFY(N'{\"name\":\"old\"}', N'lax $.name', N'new'),
                        JSON_MODIFY(N'{\"items\":[1]}', N'append lax $.items', 2);",
            )
            .unwrap(),
        );
        assert_eq!(rs_json.rows[0][0].to_display_string(), "{\"a\":1,\"arr\":[10]}");
        assert!(rs_json.rows[0][1].to_display_string().contains("\"new\""));
        assert_eq!(rs_json.rows[0][2].to_display_string(), "{\"items\":[1,2]}");
        assert_eq!(
            sess.execute_batch(
                "CREATE TABLE dbo.w16_j (id INT);
                 GO
                 SELECT id FROM dbo.w16_j FOR JSON PATH, ROOT('r'), WITHOUT_ARRAY_WRAPPER;",
            )
            .unwrap_err()
            .number,
            13620
        );

        // 2. DATETRUNC week/iso_week/millisecond/microsecond & DATEDIFF Msg 535 overflow
        let rs_dt = first_rs(
            sess.execute_batch(
                "SELECT DATETRUNC(week, CAST('2020-04-15' AS DATE)),
                        DATETRUNC(iso_week, CAST('2020-04-15' AS DATE)),
                        DATEDIFF_BIG(millisecond, '1900-01-01', '2020-01-01');",
            )
            .unwrap(),
        );
        assert_eq!(rs_dt.rows[0][0].to_display_string(), "2020-04-12");
        assert_eq!(rs_dt.rows[0][1].to_display_string(), "2020-04-13");
        assert_eq!(
            sess.execute_batch("SELECT DATEDIFF(millisecond, '1900-01-01', '2020-01-01');")
                .unwrap_err()
                .number,
            535
        );

        // 3. TOP (N) PERCENT WITH TIES
        sess.execute_batch(
            "CREATE TABLE dbo.w16_top (id INT, grp INT);
             INSERT INTO dbo.w16_top VALUES (1, 10), (2, 10), (3, 20), (4, 30);",
        )
        .unwrap();
        let rs_top = first_rs(
            sess.execute_batch("SELECT TOP (25) PERCENT WITH TIES id, grp FROM dbo.w16_top ORDER BY grp;")
                .unwrap(),
        );
        assert_eq!(rs_top.rows.len(), 2);

        // 4. Length bounds Msg 131
        assert_eq!(
            sess.execute_batch("CREATE TABLE dbo.w16_badlen (a NVARCHAR(4996));")
                .unwrap_err()
                .number,
            131
        );

        // 5. Expanded catalog views & msdb policy views
        sess.execute_batch("CREATE TYPE dbo.w16_dom FROM VARCHAR(20) NOT NULL;")
            .unwrap();
        let rs_sch = first_rs(
            sess.execute_batch("SELECT * FROM INFORMATION_SCHEMA.SCHEMATA WHERE SCHEMA_NAME = 'dbo';")
                .unwrap(),
        );
        assert_eq!(rs_sch.columns.len(), 6);
        let rs_dom = first_rs(
            sess.execute_batch("SELECT * FROM INFORMATION_SCHEMA.DOMAINS WHERE DOMAIN_NAME = 'w16_dom';")
                .unwrap(),
        );
        assert_eq!(rs_dom.columns.len(), 17);
        assert_eq!(rs_dom.rows[0][4], SqlValue::Int(20));
        let rs_cs = first_rs(sess.execute_batch("SELECT * FROM sys.syscharsets;").unwrap());
        assert_eq!(rs_cs.columns.len(), 8);
        let rs_dm = first_rs(
            sess.execute_batch("SELECT * FROM sys.database_mirroring WHERE database_id = 1;")
                .unwrap(),
        );
        assert_eq!(rs_dm.columns.len(), 21);
        let rs_pc = first_rs(
            sess.execute_batch("SELECT name, current_value FROM msdb.dbo.syspolicy_configuration ORDER BY name;")
                .unwrap(),
        );
        assert_eq!(rs_pc.rows.len(), 3);
        let rs_ph = first_rs(
            sess.execute_batch("SELECT * FROM msdb.dbo.syspolicy_system_health_state;")
                .unwrap(),
        );
        assert_eq!(rs_ph.columns.len(), 6);
        assert_eq!(rs_ph.rows.len(), 0);
    }

    #[test]
    fn wave17_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. JSON_MODIFY escapes plain strings vs raw JSON_QUERY, plus strict/append error codes
        let rs_jm = first_rs(
            sess.execute_batch(
                "SELECT JSON_MODIFY(N'{\"a\":1}', N'$.a', N'{\"x\":\"s\"}'),
                        JSON_MODIFY(N'{\"a\":1}', N'$.a', JSON_QUERY(N'{\"x\":\"s\"}'));",
            )
            .unwrap(),
        );
        assert_eq!(rs_jm.rows[0][0].to_display_string(), "{\"a\":\"{\\\"x\\\":\\\"s\\\"}\"}");
        assert_eq!(rs_jm.rows[0][1].to_display_string(), "{\"a\":{\"x\":\"s\"}}");
        assert_eq!(
            sess.execute_batch("SELECT JSON_MODIFY(N'{\"a\":1}', N'append strict $.a', 2);")
                .unwrap_err()
                .number,
            13610
        );
        assert_eq!(
            sess.execute_batch("SELECT JSON_MODIFY(N'{\"a\":1}', N'strict $.missing', 2);")
                .unwrap_err()
                .number,
            13608
        );

        // 2. FOR JSON bare ROOT + WITHOUT_ARRAY_WRAPPER (Msg 13620) and multi-row WITHOUT_ARRAY_WRAPPER
        sess.execute_batch(
            "CREATE TABLE dbo.w17_fj (id INT);
             INSERT INTO dbo.w17_fj VALUES (1), (2);",
        )
        .unwrap();
        assert_eq!(
            sess.execute_batch("SELECT id FROM dbo.w17_fj FOR JSON PATH, ROOT, WITHOUT_ARRAY_WRAPPER;")
                .unwrap_err()
                .number,
            13620
        );
        let rs_fj = first_rs(
            sess.execute_batch("SELECT id FROM dbo.w17_fj ORDER BY id FOR JSON PATH, WITHOUT_ARRAY_WRAPPER;")
                .unwrap(),
        );
        assert_eq!(rs_fj.rows[0][0].to_display_string(), "{\"id\":1},{\"id\":2}");

        // 3. DATETRUNC TIME-only input preserves time-only output
        let rs_tm = first_rs(
            sess.execute_batch("SELECT DATETRUNC(hour, CAST('12:34:56' AS TIME));")
                .unwrap(),
        );
        assert_eq!(rs_tm.rows[0][0].to_display_string(), "12:00:00");

        // 4. Expanded sys.* catalog views
        let rs_types = first_rs(
            sess.execute_batch(
                "SELECT TOP 1 collation_name FROM sys.types WHERE name = 'varchar' AND is_user_defined = 0;",
            )
            .unwrap(),
        );
        assert_eq!(
            rs_types.rows[0][0].to_display_string(),
            "SQL_Latin1_General_CP1_CI_AS"
        );
        let rs_at = first_rs(
            sess.execute_batch("SELECT default_object_id, assembly_qualified_name FROM sys.assembly_types;")
                .unwrap(),
        );
        assert_eq!(rs_at.columns.len(), 2);
        let rs_cfg = first_rs(
            sess.execute_batch("SELECT minimum, maximum, value_in_use, is_dynamic, is_advanced FROM sys.configurations;")
                .unwrap(),
        );
        assert_eq!(rs_cfg.rows.len(), 2);
        let rs_ssm = first_rs(
            sess.execute_batch("SELECT is_schema_bound, uses_native_compilation FROM sys.system_sql_modules;")
                .unwrap(),
        );
        assert_eq!(rs_ssm.columns.len(), 2);
    }

    #[test]
    fn wave18_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. Identifiers with #/$ (`col#`, `#col`, `co##l`, `co_#$#$l`) & storage options order
        sess.execute_batch(
            "CREATE TABLE dbo.w18_id (col# INT, #col INT, co##l INT, co_#$#$l INT) TEXTIMAGE_ON [PRIMARY] ON [PRIMARY];
             INSERT INTO dbo.w18_id VALUES (1, 2, 3, 4);",
        )
        .unwrap();
        let rs_id = first_rs(
            sess.execute_batch("SELECT col#, #col, co##l, co_#$#$l FROM dbo.w18_id;")
                .unwrap(),
        );
        assert_eq!(
            rs_id.rows[0],
            vec![SqlValue::Int(1), SqlValue::Int(2), SqlValue::Int(3), SqlValue::Int(4)]
        );

        // 2. SELECT 42 = ... rejected as Msg 102, while SELECT a = 42 works as alias
        assert_eq!(
            sess.execute_batch("SELECT 42 = CAST(42 AS NUMERIC(10,0));")
                .unwrap_err()
                .number,
            102
        );
        let rs_al = first_rs(sess.execute_batch("SELECT a = 42;").unwrap());
        assert_eq!(rs_al.columns[0].name, "a");
        assert_eq!(rs_al.rows[0][0], SqlValue::Int(42));

        // 3. Default DECLARE cur CURSOR FOR ... supports FETCH PRIOR/LAST, while FORWARD_ONLY raises 16911
        sess.execute_batch(
            "CREATE TABLE dbo.w18_cur (v INT);
             INSERT INTO dbo.w18_cur VALUES (10), (20);",
        )
        .unwrap();
        let rs_cur = first_rs(
            sess.execute_batch(
                "DECLARE @x INT, @y INT;
                 DECLARE c_def CURSOR FOR SELECT v FROM dbo.w18_cur ORDER BY v;
                 OPEN c_def;
                 FETCH LAST FROM c_def INTO @x;
                 FETCH PRIOR FROM c_def INTO @y;
                 CLOSE c_def; DEALLOCATE c_def;
                 SELECT @x, @y;",
            )
            .unwrap(),
        );
        assert_eq!(rs_cur.rows[0], vec![SqlValue::Int(20), SqlValue::Int(10)]);
        assert_eq!(
            sess.execute_batch(
                "DECLARE c_fwd CURSOR FORWARD_ONLY FOR SELECT v FROM dbo.w18_cur;
                 OPEN c_fwd;
                 FETCH PRIOR FROM c_fwd;",
            )
            .unwrap_err()
            .number,
            16911
        );

        // 4. JSON_MODIFY append NULL, nested raw JSON_MODIFY/JSON_QUERY in FOR JSON, unnamed col Msg 13600
        let rs_jm = first_rs(
            sess.execute_batch(
                "SELECT JSON_MODIFY(N'{\"skills\":[\"C#\"]}', N'append $.skills', NULL),
                        (SELECT JSON_QUERY(N'[\"SQL\",\"Rust\"]') AS tags FOR JSON PATH);",
            )
            .unwrap(),
        );
        assert_eq!(rs_jm.rows[0][0].to_display_string(), "{\"skills\":[\"C#\",null]}");
        assert_eq!(rs_jm.rows[0][1].to_display_string(), "[{\"tags\":[\"SQL\",\"Rust\"]}]");
        assert_eq!(
            sess.execute_batch("SELECT 1+1 FROM dbo.w18_cur FOR JSON PATH;")
                .unwrap_err()
                .number,
            13600
        );

        // 5. Catalog views + hostprocess + max_connections
        let rs_asm = first_rs(sess.execute_batch("SELECT * FROM sys.assemblies;").unwrap());
        assert_eq!(rs_asm.columns.len(), 10);
        let rs_cert = first_rs(sess.execute_batch("SELECT key_length FROM sys.certificates;").unwrap());
        assert_eq!(rs_cert.columns.len(), 1);
        let rs_hp = first_rs(
            sess.execute_batch(
                "SELECT CAST((SELECT TOP 1 hostprocess FROM sys.sysprocesses WHERE spid = @@SPID) AS INT),
                        (SELECT TOP 1 host_process_id FROM sys.dm_exec_sessions WHERE session_id = @@SPID),
                        CAST(HOST_ID() AS INT),
                        (SELECT COUNT(*) FROM sys.assembly_types),
                        sys.max_connections();",
            )
            .unwrap(),
        );
        assert_eq!(rs_hp.rows[0][0], rs_hp.rows[0][2]);
        assert_eq!(rs_hp.rows[0][1], rs_hp.rows[0][2]);
        assert_eq!(rs_hp.rows[0][3], SqlValue::Int(2));
        assert_eq!(rs_hp.rows[0][4], SqlValue::Int(32767));
        let rs_mc = first_rs(sess.execute_batch("SELECT * FROM sys.max_connections();").unwrap());
        assert_eq!(rs_mc.rows[0][0], SqlValue::Int(32767));
        assert!(sess.execute_batch("SET MAX_CONNECTIONS 3;").is_err());
    }

    #[test]
    fn wave19_babelfish_tsql_compat() {
        let inst = Instance::in_memory().unwrap();
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();
        let first_rs = |out: Vec<ExecOutput>| {
            out.into_iter()
                .find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };

        // 1. JSON_MODIFY append lax NULL on missing key + FOR JSON AUTO empty alias & raw propagation
        sess.execute_batch(
            "CREATE TABLE dbo.w19_j (id INT, j NVARCHAR(MAX));
             INSERT INTO dbo.w19_j VALUES (1, N'{\"c\":{\"e\":\"a@b.com\"}}');
             CREATE VIEW dbo.w19_jv AS SELECT id, JSON_QUERY(j, '$.c') AS jc FROM dbo.w19_j;",
        )
        .unwrap();
        let rs_j = first_rs(
            sess.execute_batch(
                "SELECT JSON_MODIFY(N'{}', N'append $.k', NULL),
                        (SELECT id AS '', j AS '' FROM dbo.w19_j FOR JSON AUTO),
                        (SELECT JSON_MODIFY(N'{\"a\":\"b\"}', N'$.a', x) FROM (SELECT id FROM dbo.w19_j FOR JSON PATH) a ([x])),
                        (SELECT JSON_MODIFY(N'{\"a\":\"b\"}', N'$.a', x) FROM (SELECT id FROM dbo.w19_j FOR JSON PATH, WITHOUT_ARRAY_WRAPPER) a ([x])),
                        (SELECT id, (SELECT JSON_QUERY(j, '$.c') FROM dbo.w19_j) AS sub_c FROM dbo.w19_j FOR JSON PATH),
                        (SELECT * FROM dbo.w19_jv FOR JSON PATH);",
            )
            .unwrap(),
        );
        assert_eq!(rs_j.rows[0][0].to_display_string(), "{\"k\":[null]}");
        assert_eq!(
            rs_j.rows[0][1].to_display_string(),
            "[{\"\":1,\"\":\"{\\\"c\\\":{\\\"e\\\":\\\"a@b.com\\\"}}\"}]"
        );
        assert_eq!(rs_j.rows[0][2].to_display_string(), "{\"a\":[{\"id\":1}]}");
        assert_eq!(rs_j.rows[0][3].to_display_string(), "{\"a\":\"{\\\"id\\\":1}\"}");
        assert_eq!(
            rs_j.rows[0][4].to_display_string(),
            "[{\"id\":1,\"sub_c\":{\"e\":\"a@b.com\"}}]"
        );
        assert_eq!(
            rs_j.rows[0][5].to_display_string(),
            "[{\"id\":1,\"jc\":{\"e\":\"a@b.com\"}}]"
        );

        // 2. SQL_VARIANT comparison (DATETIMEOFFSET + UNIQUEIDENTIFIER) & numeric > string precedence
        let rs_cmp = first_rs(
            sess.execute_batch(
                "SELECT CASE WHEN CAST('2020-10-05 09:00:00.123456-9:00' AS DATETIMEOFFSET) < CAST(CAST('2020-10-05 09:00:00.123456-8:00' AS DATETIMEOFFSET) AS SQL_VARIANT) THEN 1 ELSE 2 END,
                        CASE WHEN CAST('1E984725-C51C-4BF4-9960-E1C80E27ABA0' AS UNIQUEIDENTIFIER) < CAST(CAST('2E984725-C51C-4BF4-9960-E1C80E27ABA0' AS UNIQUEIDENTIFIER) AS SQL_VARIANT) THEN 1 ELSE 2 END,
                        CASE WHEN (SELECT DISTINCT ISNULL(hostprocess, 0) FROM sys.sysprocesses WHERE spid = @@SPID) = CAST(HOST_ID() AS INT) THEN 1 ELSE 0 END;",
            )
            .unwrap(),
        );
        assert_eq!(
            rs_cmp.rows[0],
            vec![SqlValue::Int(2), SqlValue::Int(1), SqlValue::Int(1)]
        );

        // 3. T-SQL float exponent-without-digits literals
        let rs_flt = first_rs(
            sess.execute_batch("SELECT 2E, 2E +1, 2E+ +1, -.2E-, 2.e;")
                .unwrap(),
        );
        assert_eq!(rs_flt.rows[0][0], SqlValue::Float(2.0));
        assert_eq!(rs_flt.rows[0][1], SqlValue::Float(3.0));
        assert_eq!(rs_flt.rows[0][2], SqlValue::Float(3.0));
        assert_eq!(rs_flt.rows[0][3], SqlValue::Float(-0.2));
        assert_eq!(rs_flt.rows[0][4], SqlValue::Float(2.0));
        assert!(sess.execute_batch("SELECT 2E+ 1;").is_err());

        // 4. Real DROP SCHEMA + Msg 3729 + Msg 15151
        sess.execute_batch("CREATE SCHEMA w19_s; CREATE TABLE w19_s.t (a INT);")
            .unwrap();
        assert_eq!(
            sess.execute_batch("DROP SCHEMA w19_s;").unwrap_err().number,
            3729
        );
        sess.execute_batch("DROP TABLE w19_s.t; DROP SCHEMA w19_s; CREATE SCHEMA w19_s; DROP SCHEMA w19_s;")
            .unwrap();
        assert_eq!(
            sess.execute_batch("DROP SCHEMA w19_s;").unwrap_err().number,
            15151
        );

        // 5. IDENTITY_INSERT ON @@IDENTITY + negative increment
        sess.execute_batch(
            "CREATE TABLE dbo.w19_id (c INT, id INT IDENTITY(1, -1));
             SET IDENTITY_INSERT dbo.w19_id ON;
             INSERT INTO dbo.w19_id(c, id) VALUES (1, -10);
             SET IDENTITY_INSERT dbo.w19_id OFF;",
        )
        .unwrap();
        let rs_id1 = first_rs(sess.execute_batch("SELECT @@IDENTITY;").unwrap());
        assert_eq!(rs_id1.rows[0][0].to_display_string(), "-10");
        sess.execute_batch("INSERT INTO dbo.w19_id(c) VALUES (2);").unwrap();
        let rs_id2 = first_rs(sess.execute_batch("SELECT @@IDENTITY;").unwrap());
        assert_eq!(rs_id2.rows[0][0].to_display_string(), "-11");

        // 6. @@OPTIONS in scalar UDF + procedure-scoped SET NOCOUNT
        sess.execute_batch(
            "CREATE FUNCTION dbo.w19_nc() RETURNS VARCHAR(3) AS BEGIN
                 IF ((512 & @@OPTIONS) = 512) RETURN 'ON';
                 RETURN 'OFF';
             END;",
        )
        .unwrap();
        sess.execute_batch(
            "CREATE PROCEDURE dbo.w19_pnc AS BEGIN SET NOCOUNT ON; END;",
        )
        .unwrap();
        sess.execute_batch("SET NOCOUNT OFF; EXEC dbo.w19_pnc;").unwrap();
        let rs_nc = first_rs(sess.execute_batch("SELECT dbo.w19_nc();").unwrap());
        assert_eq!(rs_nc.rows[0][0].to_display_string(), "OFF");
        sess.execute_batch("SET NOCOUNT ON;").unwrap();
        let rs_nc2 = first_rs(sess.execute_batch("SELECT dbo.w19_nc();").unwrap());
        assert_eq!(rs_nc2.rows[0][0].to_display_string(), "ON");
        sess.execute_batch("SET NOCOUNT OFF;").unwrap();

        // 7. DATETRUNC Msg 9810 per type + DATETIMEOFFSET + time-only anchoring
        assert_eq!(
            sess.execute_batch("SELECT DATETRUNC(microsecond, CAST('2004-06-17 09:32:42.566' AS DATETIME));")
                .unwrap_err()
                .number,
            9810
        );
        assert_eq!(
            sess.execute_batch("SELECT DATETRUNC(millisecond, CAST('2004-08-14 22:34:20' AS SMALLDATETIME));")
                .unwrap_err()
                .number,
            9810
        );
        assert_eq!(
            sess.execute_batch("SELECT DATETRUNC(hour, CAST('2020-04-15' AS DATE));")
                .unwrap_err()
                .number,
            9810
        );
        let rs_dtr = first_rs(
            sess.execute_batch(
                "SELECT DATETRUNC(day, '12:32:42'),
                        DATETRUNC(hour, CAST('2015-11-30 09:34:56.6574893 +05:30' AS DATETIMEOFFSET));",
            )
            .unwrap(),
        );
        assert_eq!(rs_dtr.rows[0][0].to_display_string(), "1900-01-01 00:00:00");
        assert!(
            rs_dtr.rows[0][1]
                .to_display_string()
                .ends_with("09:00:00 +05:30")
        );

        // 8. IF UPDATE outside trigger (Msg 140) & COLUMNS_UPDATED() outside trigger (NULL)
        assert_eq!(
            sess.execute_batch("IF UPDATE(x) SELECT 1;").unwrap_err().number,
            140
        );
        let rs_cu = first_rs(sess.execute_batch("SELECT COLUMNS_UPDATED();").unwrap());
        assert_eq!(rs_cu.rows[0][0], SqlValue::Null);

        // 9. Reject side-effecting DML inside functions (Msg 443), allow @tv
        assert_eq!(
            sess.execute_batch(
                "CREATE FUNCTION dbo.w19_bad_fn() RETURNS INT AS BEGIN UPDATE t SET id = 1 FROM dbo.w19_j AS t; RETURN 0; END;"
            )
            .unwrap_err()
            .number,
            443
        );
        sess.execute_batch(
            "CREATE FUNCTION dbo.w19_ok_fn() RETURNS INT AS BEGIN
                 DECLARE @tv TABLE (a INT);
                 INSERT INTO @tv VALUES (1);
                 UPDATE t SET a = 2 FROM @tv AS t;
                 RETURN (SELECT TOP 1 a FROM @tv);
             END;",
        )
        .unwrap();
        let rs_fn = first_rs(sess.execute_batch("SELECT dbo.w19_ok_fn();").unwrap());
        assert_eq!(rs_fn.rows[0][0], SqlValue::Int(2));

        // 10. sys.sysdatabases & sys.dm_exec_connections
        let rs_cat = first_rs(
            sess.execute_batch(
                "SELECT (SELECT TOP 1 cmptlevel FROM sys.sysdatabases WHERE name = 'master'),
                        (SELECT TOP 1 protocol_version FROM sys.dm_exec_connections WHERE session_id = @@SPID);",
            )
            .unwrap(),
        );
        assert_eq!(
            rs_cat.rows[0],
            vec![SqlValue::TinyInt(160), SqlValue::Int(1946157060)]
        );
    }
}
