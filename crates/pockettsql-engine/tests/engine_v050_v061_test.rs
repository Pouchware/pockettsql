use pockettsql_catalog::Instance;
use pockettsql_engine::*;
use pockettsql_types::{ExecOutput, SqlValue};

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
    let mut expected_context = vec![0; 128];
    expected_context[..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    assert_eq!(rs_ctx.rows[0][1], SqlValue::Binary(expected_context));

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

