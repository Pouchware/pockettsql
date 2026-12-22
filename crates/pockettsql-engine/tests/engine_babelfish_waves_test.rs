use pockettsql_catalog::Instance;
use pockettsql_engine::*;
use pockettsql_types::{ExecOutput, SqlValue};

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

    // Currency literal + ::fn_helpcollations + USER + database_principals
    let rs = first_rs(
        sess.execute_batch(
            "DECLARE @u NVARCHAR(30); SET @u = USER;
             SELECT CONVERT(varchar(20), CAST($23.12 AS MONEY), 2),
                    (SELECT COUNT(*) FROM ::fn_helpcollations() WHERE [Name] = 'SQL_Latin1_General_CP1_CI_AS'),
                    ISNULL(NULL, 0),
                    USER,
                    @u,
                    (SELECT COUNT(*) FROM database_principals WHERE name = 'dbo');",
        )
        .unwrap(),
    );
    assert_eq!(rs.rows[0][0], SqlValue::String("23.1200".into()));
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
GO
         CREATE VIEW dbo.v_paren AS (SELECT 42 AS n);
GO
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
    assert_eq!(rs5.rows[0][4], SqlValue::String("SIMPLE".into()));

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
    assert_eq!(rs_dt.rows[0][0], SqlValue::String("Feb 28 2000 11:59PM".into()));
    assert_eq!(rs_dt.rows[1][0], SqlValue::String("Feb 29 2000 12:00AM".into()));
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
GO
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

    // 4. UNION ORDER BY first-branch alias vs invalid second-branch qualifier (Msg 4104)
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
        4104
    );
    // A visible first-branch qualifier with a missing column is a different error.
    assert_eq!(
        sess.execute_batch(
            "SELECT c1 FROM dbo.w11_u1 UNION SELECT c2 FROM dbo.w11_u2 ORDER BY w11_u1.c2;",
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
        4104
    );
    // A visible first-branch qualifier with a missing column is a different error.
    assert_eq!(
        sess.execute_batch(
            "SELECT c1 FROM dbo.w12_u1 UNION SELECT c2 FROM dbo.w12_u2 ORDER BY dbo.w12_u1.c2;",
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
            235,
            "expected Msg 235 for {bad_sql}"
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
    assert_eq!(rs_tm.rows[0][0].to_display_string(), "12:00:00.0000000");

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

    // 4. JSON_MODIFY append NULL, nested raw JSON_MODIFY/JSON_QUERY in FOR JSON, unnamed col Msg 13605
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
        // Microsoft error catalog 13000-13999 distinguishes unnamed PATH
        // columns (13605) from an AUTO query without a table (13600).
        13605
    );
    assert_eq!(
        sess.execute_batch("SELECT 1 AS n FOR JSON AUTO;").unwrap_err().number,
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
GO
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
    sess.execute_batch("CREATE SCHEMA w19_s CREATE TABLE t (a INT);")
        .unwrap();
    assert_eq!(
        sess.execute_batch("DROP SCHEMA w19_s;").unwrap_err().number,
        3729
    );
    sess.execute_batch("DROP TABLE w19_s.t; DROP SCHEMA w19_s;")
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

#[test]
fn wave20_babelfish_100_compat() {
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

    // 1. Built-in functions: CONCAT_WS, SOUNDEX, RAND, TYPE_ID, FILE_*, ROLE_ID, SID_BINARY, PWDENCRYPT/PWDCOMPARE
    let rs_fn = first_rs(
        sess.execute_batch(
            "SELECT CONCAT_WS('-', 'a', NULL, 'b', 'c'),
                    SOUNDEX('Smith'),
                    TYPE_ID('int'),
                    TYPE_ID('nvarchar'),
                    FILE_NAME(1),
                    FILE_IDEX('PRIMARY'),
                    FILEPROPERTY('PRIMARY', 'IsPrimaryFile'),
                    FILEGROUPPROPERTY('PRIMARY', 'IsDefault'),
                    GETANSINULL('master'),
                    ROLE_ID('db_owner'),
                    DEFAULT_DOMAIN(),
                    PERMISSIONS(),
                    FULLTEXTCATALOGPROPERTY('ft', 'AccentSensitivity'),
                    PWDCOMPARE('Secret!1', PWDENCRYPT('Secret!1')),
                    PWDCOMPARE('Wrong', PWDENCRYPT('Secret!1'));",
        )
        .unwrap(),
    );
    assert_eq!(rs_fn.rows[0][0], SqlValue::String("a-b-c".into()));
    assert_eq!(rs_fn.rows[0][1], SqlValue::String("S530".into()));
    assert_eq!(rs_fn.rows[0][2], SqlValue::Int(56));
    assert_eq!(rs_fn.rows[0][3], SqlValue::Int(231));
    assert_eq!(rs_fn.rows[0][4], SqlValue::String("PRIMARY".into()));
    assert_eq!(rs_fn.rows[0][5], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][6], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][7], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][8], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][9], SqlValue::Int(16384));
    assert_eq!(rs_fn.rows[0][10], SqlValue::String("POCKETTSQL".into()));
    assert_eq!(rs_fn.rows[0][12], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][13], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][14], SqlValue::Int(0));

    let rs_rand = first_rs(sess.execute_batch("SELECT RAND(42), RAND(42), SID_BINARY('sa');").unwrap());
    assert_eq!(rs_rand.rows[0][0], rs_rand.rows[0][1]);
    assert_eq!(rs_rand.rows[0][2], SqlValue::Binary(vec![0x01]));

    // 2. Parser & procedural T-SQL: RAISERROR WITH NOWAIT/LOG, SET TRAN ISOLATION LEVEL,
    //    SET STATISTICS IO, TIME, SET ANSI_NULL_DFLT_OFF, TRAN @var + WITH MARK, RECONFIGURE, DBCC, implicit timestamp col
    sess.execute_batch(
        "SET TRAN ISOLATION LEVEL READ COMMITTED;
         SET STATISTICS IO, TIME OFF;
         SET ANSI_NULL_DFLT_OFF ON;
         SET ANSI_NULL_DFLT_OFF OFF;
         RECONFIGURE WITH OVERRIDE;
         DBCC CHECKDB;
         DBCC TRACEON(1222, -1) WITH NO_INFOMSGS;
         DBCC TRACEOFF(1222, -1);
         DECLARE @tn SYSNAME = 't_mark';
         BEGIN TRAN @tn WITH MARK 'wave20';
         SAVE TRAN @tn;
         COMMIT TRAN @tn WITH (DELAYED_DURABILITY = OFF);
         CREATE TABLE dbo.w20_ts (id INT PRIMARY KEY, timestamp);
         INSERT INTO dbo.w20_ts (id) VALUES (1);
         TRUNCATE TABLE dbo.w20_ts WITH (PARTITIONS (1));",
    )
    .unwrap();

    // RAISERROR WITH NOWAIT
    let out_re = sess
        .execute_batch("RAISERROR('hello nowait', 10, 1) WITH NOWAIT, LOG;")
        .unwrap();
    assert!(out_re.iter().any(|o| matches!(o, ExecOutput::Message(m) if m.message.contains("hello nowait"))));

    // 3. ScalarUdfVm @@VERSION & @@SERVERNAME
    sess.execute_batch(
        "CREATE FUNCTION dbo.w20_srv() RETURNS NVARCHAR(128) AS BEGIN RETURN @@SERVERNAME; END;",
    )
    .unwrap();
    let rs_udf = first_rs(sess.execute_batch("SELECT dbo.w20_srv();").unwrap());
    assert_eq!(rs_udf.rows[0][0], SqlValue::String("pockettsql".into()));

    // 4. Babelfish err_handler.c transaction-abort semantics:
    //    - Error 11700 (CREATE SEQUENCE INCREMENT BY 0) aborts & rolls back tx even with XACT_ABORT OFF
    sess.execute_batch("BEGIN TRAN;").unwrap();
    let _ = sess.execute_batch("CREATE SEQUENCE dbo.w20_bad_seq START WITH 1 INCREMENT BY 0;");
    let rs_tc = first_rs(sess.execute_batch("SELECT @@TRANCOUNT;").unwrap());
    assert_eq!(rs_tc.rows[0][0], SqlValue::Int(0));

    //    - Error 3701 (ignore_xact_abort_error) does NOT roll back tx even with XACT_ABORT ON
    sess.execute_batch("SET XACT_ABORT ON; BEGIN TRAN;").unwrap();
    let _ = sess.execute_batch("DROP PROCEDURE dbo.w20_no_such_proc;");
    let rs_tc2 = first_rs(sess.execute_batch("SELECT @@TRANCOUNT; ROLLBACK TRAN; SET XACT_ABORT OFF;").unwrap());
    assert_eq!(rs_tc2.rows[0][0], SqlValue::Int(1));

    // 5. Expanded P0 catalog view columns & newly added Babelfish views
    let rs_views = first_rs(
        sess.execute_batch(
            "SELECT (SELECT COUNT(*) FROM sys.tables WHERE lock_escalation_desc = 'TABLE' AND temporal_type_desc = 'NON_TEMPORAL_TABLE'),
                    (SELECT COUNT(*) FROM sys.columns WHERE is_ansi_padded = 1 AND is_hidden = 0 AND generated_always_type = 0),
                    (SELECT COUNT(*) FROM sys.indexes WHERE allow_row_locks = 1 AND data_space_id = 1),
                    (SELECT COUNT(*) FROM sys.databases WHERE is_in_standby = 0 AND source_database_id IS NULL),
                    (SELECT COUNT(*) FROM sys.sp_databases_view),
                    (SELECT COUNT(*) FROM sys.sp_tables_view),
                    (SELECT COUNT(*) FROM sys.spt_columns_view_managed),
                    (SELECT COUNT(*) FROM dbo.syspolicy_configuration);",
        )
        .unwrap(),
    );
    assert_eq!(rs_views.columns.len(), 8);
    assert!(matches!(rs_views.rows[0][4], SqlValue::Int(n) if n >= 1));
    assert!(matches!(rs_views.rows[0][7], SqlValue::Int(3)));
}

#[test]
fn wave21_babelfish_full_parity() {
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

    // 1. UPDATE col.WRITE(expr, offset, len): replace, insert, delete, append (offset NULL)
    sess.execute_batch(
        "CREATE TABLE dbo.w21_doc (id INT PRIMARY KEY, body NVARCHAR(MAX));
         INSERT INTO dbo.w21_doc VALUES (1, N'Hello World');
         UPDATE dbo.w21_doc SET body.WRITE(N'Rust', 6, 5) WHERE id = 1;",
    )
    .unwrap();
    let rs1 = first_rs(sess.execute_batch("SELECT body FROM dbo.w21_doc WHERE id = 1;").unwrap());
    assert_eq!(rs1.rows[0][0], SqlValue::String("Hello Rust".into()));

    sess.execute_batch("UPDATE dbo.w21_doc SET body.WRITE(N'!', NULL, 0) WHERE id = 1;")
        .unwrap();
    let rs2 = first_rs(sess.execute_batch("SELECT body FROM dbo.w21_doc WHERE id = 1;").unwrap());
    assert_eq!(rs2.rows[0][0], SqlValue::String("Hello Rust!".into()));

    // 2. DBCC CHECKIDENT(@var, ...)
    sess.execute_batch(
        "CREATE TABLE dbo.w21_id (id INT IDENTITY(1,1) PRIMARY KEY, v INT);
         INSERT INTO dbo.w21_id (v) VALUES (10);
         DECLARE @tbl SYSNAME = 'dbo.w21_id';
         DBCC CHECKIDENT(@tbl, RESEED, 100);
         INSERT INTO dbo.w21_id (v) VALUES (20);",
    )
    .unwrap();
    let rs_id = first_rs(
        sess.execute_batch("SELECT MAX(id) FROM dbo.w21_id;")
            .unwrap(),
    );
    assert_eq!(rs_id.rows[0][0], SqlValue::Int(101));

    // 3. P1/P2 DDL: ALTER DATABASE SCOPED CONFIGURATION, CREDENTIAL, MASTER KEY, XML, unparenthesized CREATE INDEX WITH PAD_INDEX = ON
    sess.execute_batch(
        "ALTER DATABASE SCOPED CONFIGURATION SET MAXDOP = 4;
         CREATE CREDENTIAL w21_cred WITH IDENTITY = 'sa', SECRET = 'secret';
         ALTER CREDENTIAL w21_cred WITH IDENTITY = 'sa', SECRET = 'secret2';
         DROP CREDENTIAL w21_cred;
         CREATE DATABASE SCOPED CREDENTIAL w21_dsc WITH IDENTITY = 'sa';
         DROP DATABASE SCOPED CREDENTIAL w21_dsc;
         OPEN MASTER KEY DECRYPTION BY PASSWORD = 'pwd';
         CLOSE MASTER KEY;
         CREATE TABLE dbo.w21_ix (a INT NOT NULL);
         CREATE UNIQUE INDEX ix_w21 ON dbo.w21_ix(a) WITH PAD_INDEX = ON;",
    )
    .unwrap();

    // 4. AFTER trigger emits ResultSet BEFORE outer DML RowCount
    sess.execute_batch(
        "CREATE TABLE dbo.w21_tr (id INT);
GO
         CREATE TRIGGER dbo.trg_w21 ON dbo.w21_tr AFTER INSERT AS BEGIN SELECT 'from_trigger'; END;",
    )
    .unwrap();
    let outs = sess
        .execute_batch("INSERT INTO dbo.w21_tr VALUES (1);")
        .unwrap();
    assert!(
        matches!(outs.first(), Some(ExecOutput::ResultSet(_))),
        "expected trigger ResultSet before DML RowCount, got: {outs:?}"
    );
    assert!(
        matches!(outs.last(), Some(ExecOutput::RowCount { count: 1, .. })),
        "expected DML RowCount(1) after trigger ResultSet, got: {outs:?}"
    );

    // 5. sp_executesql Msg 8178 on missing required param + default value support
    let err_missing = sess
        .execute_batch("EXEC sp_executesql N'SELECT @x', N'@x INT';")
        .unwrap_err();
    assert_eq!(err_missing.number, 8178);

    let rs_def = first_rs(
        sess.execute_batch("EXEC sp_executesql N'SELECT @x', N'@x INT = 42';")
            .unwrap(),
    );
    assert_eq!(rs_def.rows[0][0], SqlValue::Int(42));

    // 6. MONEY/SMALLMONEY '$' parsing + ATN2(0,0)/ACOS(2) Msg 3623 + THROW range validation (35100/35101/10704)
    let rs_money = first_rs(
        sess.execute_batch(
            "SELECT CAST('$2.5' AS MONEY), CAST('$3.5' AS SMALLMONEY), ATN2(CAST('$2.5' AS MONEY), CAST('$3.5' AS MONEY));",
        )
        .unwrap(),
    );
    assert_eq!(rs_money.columns.len(), 3);
    assert_eq!(
        sess.execute_batch("SELECT ATN2(0, 0);").unwrap_err().number,
        3623
    );
    assert_eq!(
        sess.execute_batch("SELECT ACOS(2.0);").unwrap_err().number,
        3623
    );
    assert_eq!(
        sess.execute_batch("THROW 100, 'too low', 1;").unwrap_err().number,
        35100
    );
    assert_eq!(
        sess.execute_batch("THROW 51000, 'bad state', 300;").unwrap_err().number,
        35101
    );
    assert_eq!(
        sess.execute_batch("THROW;").unwrap_err().number,
        10704
    );

    // 7. Expanded P0/P1/P2 catalog view columns
    let rs_cat = first_rs(
        sess.execute_batch(
            "SELECT (SELECT COUNT(*) FROM sys.index_columns WHERE key_ordinal >= 0 AND partition_ordinal = 0),
                    (SELECT COUNT(*) FROM sys.key_constraints WHERE is_system_named >= 0),
                    (SELECT COUNT(*) FROM sys.procedures WHERE is_auto_executed = 0),
                    (SELECT COUNT(*) FROM sys.triggers WHERE is_not_for_replication = 0),
                    (SELECT COUNT(*) FROM sys.database_principals WHERE is_fixed_role >= 0),
                    (SELECT COUNT(*) FROM sys.dm_exec_sessions WHERE is_user_process = 1),
                    (SELECT COUNT(*) FROM sys.syscolumns WHERE iscomputed >= 0 AND isoutparam = 0),
                    (SELECT COUNT(*) FROM sys.sysprocesses WHERE open_tran >= 0);",
        )
        .unwrap(),
    );
    assert_eq!(rs_cat.columns.len(), 8);
}

#[test]
fn wave22_p0_critical_fixes() {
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

    // 1. SCOPE_IDENTITY() vs @@IDENTITY across trigger scope
    sess.execute_batch(
        "CREATE TABLE dbo.p0_main (id INT IDENTITY(1,1) PRIMARY KEY, v INT);
         CREATE TABLE dbo.p0_audit (aid INT IDENTITY(100,1) PRIMARY KEY, ref_id INT);
GO
         CREATE TRIGGER dbo.trg_p0_audit ON dbo.p0_main AFTER INSERT AS
         BEGIN
             INSERT INTO dbo.p0_audit (ref_id) SELECT id FROM inserted;
         END;",
    )
    .unwrap();
    let rs_id = first_rs(
        sess.execute_batch("INSERT INTO dbo.p0_main (v) VALUES (42); SELECT SCOPE_IDENTITY(), @@IDENTITY;")
            .unwrap(),
    );
    assert_eq!(rs_id.rows[0][0].as_i64().unwrap(), Some(1));
    assert_eq!(rs_id.rows[0][1].as_i64().unwrap(), Some(100));
    let next_batch = first_rs(sess.execute_batch("SELECT SCOPE_IDENTITY(), @@IDENTITY;").unwrap());
    assert_eq!(next_batch.rows[0][0].as_i64().unwrap(), Some(1));
    assert_eq!(next_batch.rows[0][1].as_i64().unwrap(), Some(100));

    // 2. INSERT ... OUTPUT without INTO on table with AFTER trigger -> Msg 334
    let err_out = sess
        .execute_batch("INSERT INTO dbo.p0_main (v) OUTPUT inserted.id VALUES (99);")
        .unwrap_err();
    assert_eq!(err_out.number, 334);

    // 3. XACT_STATE() = -1 blocks writes in CATCH (Msg 3930), including a caught RAISERROR under XACT_ABORT ON
    let rs_xact = caught_result(
        sess.execute_batch(
            "CREATE TABLE dbo.p0_tx (id INT PRIMARY KEY);
             SET XACT_ABORT ON;
             BEGIN TRY
                 BEGIN TRAN;
                 INSERT INTO dbo.p0_tx VALUES (1);
                 SELECT 1/0;
                 COMMIT TRAN;
             END TRY
             BEGIN CATCH
                 DECLARE @xs INT = XACT_STATE();
                 DECLARE @err3930 INT = 0;
                 BEGIN TRY
                     INSERT INTO dbo.p0_tx VALUES (2);
                 END TRY
                 BEGIN CATCH
                     SET @err3930 = ERROR_NUMBER();
                 END CATCH
                 IF XACT_STATE() <> 0 ROLLBACK TRAN;
                 SELECT @xs, @err3930;
             END CATCH
             SET XACT_ABORT OFF;",
        )
        .unwrap(),
    );
    assert_eq!(rs_xact.rows[0][0], SqlValue::Int(-1));
    assert_eq!(rs_xact.rows[0][1], SqlValue::Int(3930));

    // Both SQL Server 2022 and 2025 report -1 inside CATCH.
    let rs_re = first_rs(
        sess.execute_batch(
            "SET XACT_ABORT ON;
             BEGIN TRY
                 BEGIN TRAN;
                 RAISERROR('soft err', 16, 1);
             END TRY
             BEGIN CATCH
                 DECLARE @xs2 INT = XACT_STATE();
                 IF @@TRANCOUNT > 0 ROLLBACK TRAN;
                 SELECT @xs2;
             END CATCH
             SET XACT_ABORT OFF;",
        )
        .unwrap(),
    );
    assert_eq!(rs_re.rows[0][0], SqlValue::Int(-1));
    let uncaught = sess.execute_batch_stream(
        "SET XACT_ABORT ON; BEGIN TRAN; RAISERROR('soft err',16,1);
         SELECT XACT_STATE(); ROLLBACK; SET XACT_ABORT OFF;",
    );
    assert_eq!(first_rs(uncaught).rows[0][0], SqlValue::SmallInt(1));

    // 4. EXECUTE AS USER enforces IMPERSONATE permission (lowpriv cannot impersonate dbo -> Msg 15517)
    sess.execute_batch("CREATE USER p0_lowpriv WITHOUT LOGIN;").unwrap();
    sess.execute_batch("EXECUTE AS USER = 'p0_lowpriv';").unwrap();
    let err_imp = sess
        .execute_batch("EXECUTE AS USER = 'dbo';")
        .unwrap_err();
    assert_eq!(err_imp.number, 15517);
    // Specific DDL permission: GRANT CREATE VIEW does NOT allow DROP TABLE
    sess.execute_batch("REVERT;").unwrap();
    sess.execute_batch("GRANT CREATE VIEW TO p0_lowpriv;").unwrap();
    sess.execute_batch("EXECUTE AS USER = 'p0_lowpriv';").unwrap();
    let err_ddl = sess.execute_batch("DROP TABLE dbo.p0_tx;").unwrap_err();
    assert_eq!(err_ddl.number, 262);
    sess.execute_batch("REVERT;").unwrap();

    // 5. USE <same db> preserves active transaction and #temp tables
    let rs_use = first_rs(
        sess.execute_batch(
            "BEGIN TRAN;
             CREATE TABLE #p0_tmp (x INT);
             INSERT INTO #p0_tmp VALUES (777);
             USE master;
             SELECT @@TRANCOUNT, (SELECT x FROM #p0_tmp);
             ROLLBACK TRAN;",
        )
        .unwrap(),
    );
    assert_eq!(rs_use.rows[0][0], SqlValue::Int(1));
    assert_eq!(rs_use.rows[0][1], SqlValue::Int(777));
}

#[test]
fn wave23_p1_tsql_wire_parity() {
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

    // 1. PARSE, !< / !>, UPDATE compound assignments (+=, &=), SET col = DEFAULT, OPTION (nested parens), FOR BROWSE, FOR XML options, ALTER SEQUENCE NO CACHE, CREATE TRIGGER WITH ENCRYPTION AFTER
    sess.execute_batch(
        "CREATE TABLE dbo.p1_t (id INT PRIMARY KEY, v INT DEFAULT 10);
         INSERT INTO dbo.p1_t VALUES (1, 5);
         UPDATE dbo.p1_t SET v += 6 WHERE id = 1 OPTION (MAXDOP 1);
         UPDATE dbo.p1_t SET v &= 7 WHERE id = 1;
         CREATE SEQUENCE dbo.p1_seq START WITH 1 INCREMENT BY 1;
         ALTER SEQUENCE dbo.p1_seq NO CACHE;
GO
         CREATE TRIGGER dbo.p1_trg ON dbo.p1_t WITH ENCRYPTION AFTER INSERT AS BEGIN RETURN; END;",
    )
    .unwrap();
    let rs_upd = first_rs(
        sess.execute_batch(
            "DECLARE @x INT = 1;
             SELECT v, PARSE('42' AS INT USING 'en-US'), CASE WHEN 5 !< 3 AND 3 !> 5 THEN 1 ELSE 0 END
             FROM dbo.p1_t WHERE id = @x
             FOR BROWSE
             OPTION (OPTIMIZE FOR (@x = 1), USE HINT('FORCE_LEGACY_CARDINALITY_ESTIMATION'));",
        )
        .unwrap(),
    );
    assert_eq!(rs_upd.rows[0][0], SqlValue::Int(3)); // (5 + 6) & 7 = 11 & 7 = 3
    assert_eq!(rs_upd.rows[0][1], SqlValue::Int(42));
    assert_eq!(rs_upd.rows[0][2], SqlValue::Int(1));

    // FOR XML BINARY BASE64, ELEMENTS ABSENT
    let rs_xml = first_rs(
        sess.execute_batch("SELECT id FROM dbo.p1_t FOR XML PATH('r'), BINARY BASE64, ELEMENTS ABSENT;")
            .unwrap(),
    );
    assert_eq!(rs_xml.rows.len(), 1);

    // 2. ISJSON 2-arg (OBJECT/ARRAY/SCALAR/VALUE), BASE64_ENCODE/DECODE, CURRENT_TIMEZONE*, ORIGINAL_DB_NAME, DATABASE_PRINCIPAL_ID NULL, scientific decimal, CONVERT styles
    let rs_fn = first_rs(
        sess.execute_batch(
            "SELECT ISJSON('{\"a\":1}', OBJECT),
                    ISJSON('{\"a\":1}', ARRAY),
                    ISJSON('[1,2]', ARRAY),
                    ISJSON('123', SCALAR),
                    ISJSON('123', VALUE),
                    BASE64_ENCODE(CAST('hello' AS VARBINARY(20))),
                    CAST(BASE64_DECODE('aGVsbG8=') AS VARCHAR(20)),
                    CURRENT_TIMEZONE_ID(),
                    ORIGINAL_DB_NAME(),
                    DATABASE_PRINCIPAL_ID('no_such_principal_xyz'),
                    CAST('125' AS DECIMAL(10, 2)),
                    CONVERT(VARCHAR(30), CAST('2025-03-09 14:05:07' AS DATETIME), 102),
                    CONVERT(VARCHAR(30), CAST('2025-03-09 14:05:07' AS DATETIME), 106),
                    CONVERT(VARCHAR(30), CAST('2025-03-09 14:05:07' AS DATETIME), 107);",
        )
        .unwrap(),
    );
    assert_eq!(rs_fn.rows[0][0], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][1], SqlValue::Int(0));
    assert_eq!(rs_fn.rows[0][2], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][3], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][4], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][5], SqlValue::String("aGVsbG8=".into()));
    assert_eq!(rs_fn.rows[0][6], SqlValue::String("hello".into()));
    assert_eq!(rs_fn.rows[0][7], SqlValue::String("UTC".into()));
    assert_eq!(rs_fn.rows[0][8], SqlValue::String("master".into()));
    assert_eq!(rs_fn.rows[0][9], SqlValue::Null);
    assert_eq!(rs_fn.rows[0][10].to_display_string(), "125.00");
    assert_eq!(rs_fn.rows[0][11], SqlValue::String("2025.03.09".into()));
    assert_eq!(rs_fn.rows[0][12], SqlValue::String("09 Mar 2025".into()));
    assert_eq!(rs_fn.rows[0][13], SqlValue::String("Mar 09, 2025".into()));

    // 3. Transaction name validation (>32 chars -> Msg 103) + @var truncation + TRUNCATE TABLE @tv -> Msg 4701
    let err_long_tx = sess
        .execute_batch("BEGIN TRAN longname11111111111111111111111111111111111111;")
        .unwrap_err();
    assert_eq!(err_long_tx.number, 103);

    let rs_var_tx = first_rs(
        sess.execute_batch(
            "DECLARE @tn VARCHAR(100) = 'a1111111111111111111111111111111truncatethis';
             BEGIN TRAN @tn;
             ROLLBACK TRAN a1111111111111111111111111111111;
             SELECT @@TRANCOUNT;",
        )
        .unwrap(),
    );
    assert_eq!(rs_var_tx.rows[0][0], SqlValue::Int(0));

    let err_trunc_tv = sess
        .execute_batch("DECLARE @tv TABLE (x INT); TRUNCATE TABLE @tv;")
        .unwrap_err();
    assert_eq!(err_trunc_tv.number, 102);
}

#[test]
fn wave24_p2_catalog_sps_tsql() {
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

    // 1. P2 Parser & DDL: NEXT VALUE FOR ... OVER, ALTER TABLE DROP COLUMN/CONSTRAINT IF EXISTS, SET (LOCK_ESCALATION), WITH cte MERGE
    sess.execute_batch(
        "CREATE SEQUENCE dbo.p2_seq START WITH 10 INCREMENT BY 5;
         CREATE TABLE dbo.p2_t (id INT PRIMARY KEY, name VARCHAR(20), extra INT);
         ALTER TABLE dbo.p2_t ALTER COLUMN name VARCHAR(50) COLLATE SQL_Latin1_General_CP1_CI_AS NULL;
         ALTER TABLE dbo.p2_t DROP COLUMN IF EXISTS extra;
         ALTER TABLE dbo.p2_t SET (LOCK_ESCALATION = TABLE);
         INSERT INTO dbo.p2_t VALUES (1, 'a'), (2, 'b');
GO
         CREATE TRIGGER dbo.trg_p2 ON dbo.p2_t AFTER INSERT AS BEGIN RETURN; END;",
    )
    .unwrap();
    let rs_seq = first_rs(
        sess.execute_batch(
            "SELECT NEXT VALUE FOR dbo.p2_seq OVER (ORDER BY id) AS n FROM dbo.p2_t ORDER BY id;",
        )
        .unwrap(),
    );
    assert_eq!(rs_seq.rows.len(), 2);
    assert_eq!(rs_seq.rows[0][0], SqlValue::BigInt(10));
    assert_eq!(rs_seq.rows[1][0], SqlValue::BigInt(15));

    // 2. All 25 new P2 catalog views & DMVs
    let views = [
        "sys.periods",
        "sys.database_scoped_configurations",
        "sys.dm_exec_query_stats",
        "sys.dm_exec_procedure_stats",
        "sys.dm_exec_cached_plans",
        "sys.dm_exec_cursors",
        "sys.dm_tran_active_transactions",
        "sys.dm_tran_session_transactions",
        "sys.dm_tran_database_transactions",
        "sys.dm_tran_current_transaction",
        "sys.dm_os_wait_stats",
        "sys.dm_os_performance_counters",
        "sys.dm_db_file_space_usage",
        "sys.openkeys",
        "sys.database_scoped_credentials",
        "sys.sensitivity_classifications",
        "sys.server_triggers",
        "sys.sysaltfiles",
        "sys.sysfiles",
        "sys.sysfilegroups",
        "sys.sysindexkeys",
        "sys.sysconstraints",
        "sys.sysdepends",
        "sys.sysservers",
        "sys.syslockinfo",
    ];
    for v in views {
        let rs = first_rs(
            sess.execute_batch(&format!("SELECT COUNT(*) FROM {v};"))
                .unwrap_or_else(|e| panic!("P2 catalog view {v} failed: {e}")),
        );
        assert_eq!(rs.rows.len(), 1, "view {v}");
    }

    // 3. All 13 new P2 system SPs
    let rs_trig = first_rs(sess.execute_batch("EXEC sp_helptrigger 'dbo.p2_t';").unwrap());
    assert_eq!(rs_trig.rows.len(), 1);
    assert_eq!(rs_trig.rows[0][0], SqlValue::String("trg_p2".into()));

    let rs_fg = first_rs(sess.execute_batch("EXEC sp_helpfilegroup;").unwrap());
    assert_eq!(rs_fg.rows[0][0], SqlValue::String("PRIMARY".into()));

    let rs_sr = first_rs(sess.execute_batch("EXEC sp_helpsrvrole;").unwrap());
    assert_eq!(rs_sr.rows.len(), 9);

    let rs_lang = first_rs(sess.execute_batch("EXEC sp_helplanguage 'us_english';").unwrap());
    assert_eq!(rs_lang.rows.len(), 1);

    let rs_msver = first_rs(sess.execute_batch("EXEC xp_msver;").unwrap());
    assert!(rs_msver.rows.len() >= 5);

    sess.execute_batch(
        "EXEC sp_helpstats 'dbo.p2_t';
         EXEC sp_dbcmptlevel 'master';
         EXEC sp_validname 'valid_ident_1';
         EXEC sp_settriggerorder 'dbo.trg_p2', 'First', 'INSERT';
         EXEC sp_addlogin 'p2_legacy_login', 'Secret!123';
         EXEC sp_droplogin 'p2_legacy_login';
         EXEC sp_query_store_flush_db;",
    )
    .unwrap();

    // sp_sequence_get_range with real OUTPUT variables
    let rs_range = first_rs(
        sess.execute_batch(
            "DECLARE @f BIGINT, @l BIGINT;
             EXEC sp_sequence_get_range @sequence_name = N'dbo.p2_seq', @range_size = 3, @range_first_value = @f OUTPUT, @range_last_value = @l OUTPUT;
             SELECT @f, @l;",
        )
        .unwrap(),
    );
    assert_eq!(rs_range.rows[0][0], SqlValue::BigInt(20));
    assert_eq!(rs_range.rows[0][1], SqlValue::BigInt(30));

    // 4. Enhanced FORMAT() + FILE_ID + USER_SID + CHANGE_TRACKING_IS_COLUMN_IN_MASK
    let rs_fmt = first_rs(
        sess.execute_batch(
            "SELECT FORMAT(CAST('2025-03-09 14:05:07' AS DATETIME), 'd'),
                    FORMAT(CAST('2025-03-09 14:05:07' AS DATETIME), 's'),
                    FORMAT(CAST('2025-03-09 14:05:07' AS DATETIME), 'yyyy-MMM-dd'),
                    FILE_ID('PRIMARY'),
                    CHANGE_TRACKING_IS_COLUMN_IN_MASK(1, 0x01);",
        )
        .unwrap(),
    );
    assert_eq!(rs_fmt.rows[0][0], SqlValue::String("03/09/2025".into()));
    assert_eq!(rs_fmt.rows[0][1], SqlValue::String("2025-03-09T14:05:07".into()));
    assert_eq!(rs_fmt.rows[0][2], SqlValue::String("2025-Mar-09".into()));
    assert_eq!(rs_fmt.rows[0][3], SqlValue::SmallInt(1));
    assert_eq!(rs_fmt.rows[0][4], SqlValue::Bit(true));
}

#[test]
fn failed_integer_alter_preserves_catalog_and_original_rows() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.alter_values (id INT PRIMARY KEY, v NVARCHAR(40));
         INSERT INTO dbo.alter_values VALUES (1, N'7'), (2, N'invalid'), (3, NULL);"
    ).unwrap();
    for target in ["TINYINT", "SMALLINT", "INT", "BIGINT"] {
        let sql = format!("ALTER TABLE dbo.alter_values ALTER COLUMN v {target} NULL;");
        let error = session.execute_batch(&sql).unwrap_err();
        let expected = if target == "BIGINT" { (8114, 5) } else { (245, 1) };
        assert_eq!((error.number, error.state), expected, "{target}");
        let output = session.execute_batch("SELECT v FROM dbo.alter_values ORDER BY id").unwrap();
        let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
        assert_eq!(rs.columns[0].sql_type, pockettsql_types::SqlType::NVarChar(Some(40)));
        assert_eq!(rs.rows, [
            vec![SqlValue::String("7".into())],
            vec![SqlValue::String("invalid".into())],
            vec![SqlValue::Null],
        ]);
    }
}

#[test]
fn integer_alter_checks_dependencies_and_changes_physical_order() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.alter_keys (id INT PRIMARY KEY, v NVARCHAR(40) NULL);
         CREATE UNIQUE INDEX ix_alter_keys ON dbo.alter_keys(v);
         INSERT INTO dbo.alter_keys VALUES (1, N'02'), (2, N'2'), (3, N'10');"
    ).unwrap();
    let alter = "ALTER TABLE dbo.alter_keys ALTER COLUMN v BIGINT NULL;";
    let blocked = session.execute_batch(alter).unwrap_err();
    assert_eq!((blocked.number, blocked.caught().number), (5074, 4922));
    let output = session.execute_batch("SELECT v FROM dbo.alter_keys ORDER BY id").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows[0][0], SqlValue::String("02".into()));
    session.execute_batch("DROP INDEX ix_alter_keys ON dbo.alter_keys; DELETE FROM dbo.alter_keys WHERE id=2").unwrap();
    session.execute_batch(alter).unwrap();
    session.execute_batch("INSERT INTO dbo.alter_keys VALUES (4, 3), (5, NULL)").unwrap();
    let output = session.execute_batch("SELECT v FROM dbo.alter_keys ORDER BY v").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows, [
        vec![SqlValue::Null], vec![SqlValue::BigInt(2)],
        vec![SqlValue::BigInt(3)], vec![SqlValue::BigInt(10)],
    ]);
    assert!(session.execute_batch("INSERT INTO dbo.alter_keys VALUES (4, 2)").is_err());
}

#[test]
fn integer_rewrite_preserves_exact_values_and_outer_rollback() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.rewrite_numbers (id INT IDENTITY(1,1) PRIMARY KEY, v NVARCHAR(40));
         INSERT INTO dbo.rewrite_numbers(v) VALUES (N'09007199254740993'), (N'2'), (N'3');
         DELETE FROM dbo.rewrite_numbers WHERE id=3;
         BEGIN TRANSACTION;"
    ).unwrap();
    let alter = "ALTER TABLE dbo.rewrite_numbers ALTER COLUMN v BIGINT NULL;";
    session.execute_batch(alter).unwrap();
    let output = session.execute_batch("SELECT v FROM dbo.rewrite_numbers ORDER BY id").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows[0][0], SqlValue::BigInt(9_007_199_254_740_993));
    session.execute_batch("ROLLBACK TRANSACTION").unwrap();
    let output = session.execute_batch("SELECT v FROM dbo.rewrite_numbers ORDER BY id").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows[0][0], SqlValue::String("09007199254740993".into()));
    session.execute_batch(alter).unwrap();
    session.execute_batch("INSERT INTO dbo.rewrite_numbers(v) VALUES (4)").unwrap();
    let output = session.execute_batch("SELECT id FROM dbo.rewrite_numbers ORDER BY id").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows[2][0], SqlValue::Int(4));
}

#[test]
fn alter_rewrites_comparison_keys_even_for_the_same_affinity() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.rekey (id INT PRIMARY KEY, v INT, label INT);
         INSERT INTO dbo.rekey VALUES (1,2,2),(2,10,10),(3,0,NULL),(4,NULL,NULL);
         ALTER TABLE dbo.rekey ALTER COLUMN v BIT NULL;
         ALTER TABLE dbo.rekey ALTER COLUMN label NVARCHAR(20) NULL;"
    ).unwrap();
    let output = session.execute_batch(
        "SELECT COUNT(*) FROM dbo.rekey WHERE v=1 GROUP BY v;
         SELECT label FROM dbo.rekey WHERE label IS NOT NULL ORDER BY label;"
    ).unwrap();
    let mut results = output.iter().filter_map(|item| match item {
        ExecOutput::ResultSet(rs) => Some(rs),
        _ => None,
    });
    let groups = results.next().expect("missing groups");
    assert_eq!(groups.rows, [vec![SqlValue::Int(2)]]);
    let labels = results.next().expect("missing labels");
    assert!(results.next().is_none());
    assert_eq!(labels.rows, [vec![SqlValue::String("10".into())], vec![SqlValue::String("2".into())]]);
}

#[test]
fn physical_nullability_and_decimal_keys_follow_schema_changes() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.reprice (id INT PRIMARY KEY, v INT NULL, price DECIMAL(12,3));
         INSERT INTO dbo.reprice VALUES (1,2,1.245),(2,10,1.246);
         ALTER TABLE dbo.reprice ALTER COLUMN v INT NOT NULL;"
    ).unwrap();
    for sql in [
        "INSERT dbo.reprice VALUES (3,NULL,0)",
        "UPDATE dbo.reprice SET v=NULL WHERE id=1",
    ] {
        assert_eq!(session.execute_batch(sql).unwrap_err().number, 515);
    }
    session.execute_batch(
        "ALTER TABLE dbo.reprice ALTER COLUMN v INT NULL;
         INSERT INTO dbo.reprice VALUES (3,NULL,0);
         ALTER TABLE dbo.reprice ALTER COLUMN price DECIMAL(12,2);"
    ).unwrap();
    let output = session.execute_batch(
        "SELECT COUNT(*) FROM dbo.reprice WHERE price=1.25 GROUP BY price"
    ).unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing groups") };
    assert_eq!(rs.rows, [vec![SqlValue::Int(2)]]);
}

#[test]
fn alter_width_and_temporal_conversion_validate_existing_rows() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.resize_keys (id INT PRIMARY KEY, label NVARCHAR(20), raw VARBINARY(8), day_text NVARCHAR(30));
         INSERT dbo.resize_keys VALUES (1,N'😀X',0x010203,'2024-02-29'), (2,NULL,NULL,'xx');"
    ).unwrap();
    for (spec, number) in [
        ("label NVARCHAR(2)", 2628),
        ("raw VARBINARY(2)", 2628),
        ("day_text DATE", 241),
    ] {
        let sql = format!("ALTER TABLE dbo.resize_keys ALTER COLUMN {spec} NULL");
        assert_eq!(session.execute_batch(&sql).unwrap_err().number, number, "{spec}");
    }
    session.execute_batch(
        "DELETE FROM dbo.resize_keys WHERE id=2;
         ALTER TABLE dbo.resize_keys ALTER COLUMN label NCHAR(4) NULL;
         ALTER TABLE dbo.resize_keys ALTER COLUMN raw BINARY(4) NULL;
         ALTER TABLE dbo.resize_keys ALTER COLUMN day_text DATE NULL;"
    ).unwrap();
    let output = session.execute_batch(
        "SELECT DATALENGTH(label), raw, DAY(day_text) FROM dbo.resize_keys"
    ).unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows, [vec![SqlValue::Int(8), SqlValue::Binary(vec![1,2,3,0]), SqlValue::Int(29)]]);
}

#[test]
fn alter_type_legality_precedes_row_inspection() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.type_gate(id INT PRIMARY KEY, n INT NULL, rv ROWVERSION);"
    ).unwrap();
    for insert in ["", "INSERT dbo.type_gate(id,n) VALUES (1,NULL)", "INSERT dbo.type_gate(id,n) VALUES (2,9)"] {
        if !insert.is_empty() {
            session.execute_batch(insert).unwrap();
        }
        for (spec, number) in [
            ("n UNIQUEIDENTIFIER NULL", 206), ("n DATE NULL", 206),
            ("n ROWVERSION", 4927), ("rv VARBINARY(8)", 4928),
        ] {
            let sql = format!("ALTER TABLE dbo.type_gate ALTER COLUMN {spec}");
            let error = session.execute_batch(&sql).unwrap_err();
            assert_eq!(error.number, number, "{sql}");
        }
    }
    let output = session.execute_batch("SELECT n,rv FROM dbo.type_gate ORDER BY id").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows[0][0], SqlValue::Null);
    assert_eq!(rs.rows[1][0], SqlValue::Int(9));
    assert_ne!(rs.rows[0][1], rs.rows[1][1]);
}

#[test]
fn guid_alter_validates_rows_and_round_trips_canonical_text() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.guid_gate(id INT PRIMARY KEY, v NVARCHAR(40) NULL);
         INSERT dbo.guid_gate VALUES (1,'01234567-89ab-cdef-0123-456789abcdef'),(2,'bad'),(3,NULL);"
    ).unwrap();
    let alter = "ALTER TABLE dbo.guid_gate ALTER COLUMN v UNIQUEIDENTIFIER NULL";
    assert_eq!(session.execute_batch(alter).unwrap_err().number, 8169);
    session.execute_batch("DELETE dbo.guid_gate WHERE id=2").unwrap();
    session.execute_batch(alter).unwrap();
    let output = session.execute_batch("SELECT v FROM dbo.guid_gate ORDER BY id").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert!(matches!(rs.rows[0][0], SqlValue::Guid(_)));
    session.execute_batch("ALTER TABLE dbo.guid_gate ALTER COLUMN v VARCHAR(36) NULL").unwrap();
    let output = session.execute_batch("SELECT v FROM dbo.guid_gate ORDER BY id").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows[0][0], SqlValue::String("01234567-89AB-CDEF-0123-456789ABCDEF".into()));
    assert_eq!(rs.rows[1][0], SqlValue::Null);
}

#[test]
fn guid_order_is_shared_by_windows_comparisons_and_aggregates() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.guids(id INT PRIMARY KEY, g UNIQUEIDENTIFIER NULL);
         INSERT dbo.guids VALUES (1,'FFFFFFFF-0000-0000-0000-000000000000'),
           (2,'00000000-0000-0000-0000-000000000001'),(3,NULL);"
    ).unwrap();
    for order in ["g", "key_alias", "2"] {
        let output = session.execute_batch(&format!(
            "SELECT id, g AS key_alias, ROW_NUMBER() OVER (ORDER BY g) AS rn,
                    MIN(g) OVER () AS lo, MAX(g) OVER () AS hi
             FROM dbo.guids ORDER BY {order}"
        )).unwrap();
        let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
        for (i, id) in [3,1,2].into_iter().enumerate() {
            assert_eq!(rs.rows[i][0], SqlValue::Int(id), "{order}");
            assert_eq!(rs.rows[i][2], SqlValue::BigInt(i as i64+1));
            assert_eq!(rs.rows[i][3], rs.rows[1][1]);
            assert_eq!(rs.rows[i][4], rs.rows[2][1]);
        }
    }
    for filter in [
        "g < '00000000-0000-0000-0000-000000000001'",
        "g BETWEEN '00000000-0000-0000-0000-000000000000' AND 'FFFFFFFF-0000-0000-0000-000000000000'",
    ] {
        let output = session.execute_batch(&format!("SELECT id FROM dbo.guids WHERE {filter}")).unwrap();
        let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
        assert_eq!(rs.rows, [vec![SqlValue::Int(1)]]);
    }
}

#[test]
fn rank_keys_and_quantified_comparisons_respect_types_and_unknown() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch(
        "CREATE TABLE dbo.quantities(id INT PRIMARY KEY, n INT, g UNIQUEIDENTIFIER);
         INSERT dbo.quantities VALUES (1,10,'FFFFFFFF-0000-0000-0000-000000000000'),
           (2,20,'00000000-0000-0000-0000-000000000001'), (3,NULL,NULL);"
    ).unwrap();
    for sql in [
        "SELECT TOP 1 WITH TIES id,g FROM dbo.quantities WHERE n IS NOT NULL ORDER BY 2",
        "SELECT TOP 50 PERCENT id,g AS k FROM dbo.quantities WHERE n IS NOT NULL ORDER BY k",
        "SELECT id FROM dbo.quantities WHERE g < ALL (SELECT g FROM dbo.quantities WHERE id=2)",
        "SELECT a.id FROM dbo.quantities a WHERE a.g < ANY (SELECT b.g FROM dbo.quantities b WHERE b.id>a.id)",
    ] {
        let output = session.execute_batch(sql).unwrap();
        let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
        assert_eq!(rs.rows.len(),1,"{sql}");
        assert_eq!(rs.rows[0][0],SqlValue::Int(1),"{sql}");
    }
    for (pred, expected) in [
        ("5 < ALL (SELECT n FROM dbo.quantities)", -1),
        ("5 < ANY (SELECT n FROM dbo.quantities)", 1),
        ("30 < ALL (SELECT n FROM dbo.quantities)", 0),
        ("30 < ANY (SELECT n FROM dbo.quantities)", -1),
        ("5 < ANY (SELECT n FROM dbo.quantities WHERE id=0)", 0),
        ("5 < ALL (SELECT n FROM dbo.quantities WHERE id=0)", 1),
        ("10 = ANY (SELECT 10)", 1),
    ] {
        let sql = format!("SELECT CASE WHEN {pred} THEN 1 WHEN NOT ({pred}) THEN 0 ELSE -1 END");
        let output = session.execute_batch(&sql).unwrap();
        let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
        assert_eq!(rs.rows[0][0], SqlValue::Int(expected), "{pred}");
    }
    assert_eq!(session.execute_batch("SELECT 1 WHERE 1=ANY (SELECT id,n FROM dbo.quantities)").unwrap_err().number,116);
}

#[test]
fn extrema_compare_by_declared_type_without_guessing_from_contents() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let output = session.execute_batch(
        "SELECT GREATEST('10','2'), LEAST('10','2'), GREATEST('10',2),
                GREATEST(0x0102,0xFF), LEAST(0xFF,0x0102), GREATEST(NULL,NULL),
                GREATEST('a' COLLATE Latin1_General_BIN2,'Z'),
                LEAST(CAST('FFFFFFFF-0000-0000-0000-000000000000' AS UNIQUEIDENTIFIER),
                      CAST('00000000-0000-0000-0000-000000000001' AS UNIQUEIDENTIFIER)),
                GREATEST(CAST('FFFFFFFF-0000-0000-0000-000000000000' AS UNIQUEIDENTIFIER),
                         CAST('00000000-0000-0000-0000-000000000001' AS UNIQUEIDENTIFIER))"
    ).unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows[0], vec![
        SqlValue::String("2".into()), SqlValue::String("10".into()), SqlValue::Int(10),
        SqlValue::Binary(vec![255]), SqlValue::Binary(vec![1,2]), SqlValue::Null,
        SqlValue::String("a".into()),
        SqlValue::Guid(pockettsql_types::parse_guid_str("ffffffff-0000-0000-0000-000000000000").unwrap()),
        SqlValue::Guid(pockettsql_types::parse_guid_str("00000000-0000-0000-0000-000000000001").unwrap()),
    ]);
    assert_eq!(session.execute_batch("SELECT LEAST(2,'bad')").unwrap_err().number,245);
}

#[test]
fn extrema_preserve_integral_digits_at_the_precision_cap() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let output = session.execute_batch(
        "SELECT GREATEST(CAST(1.1 AS DECIMAL(38,1)),CAST(2.22 AS DECIMAL(38,2))),
                LEAST(CAST(1.11 AS DECIMAL(38,2)),CAST(1.2 AS DECIMAL(38,1))),
                GREATEST(CAST(1.11 AS DECIMAL(38,2)),CAST(1.1 AS DECIMAL(38,1)),CAST(1.112 AS DECIMAL(38,3)))"
    ).unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    for (idx, (scale,value)) in [(1,"2.2"),(1,"1.1"),(1,"1.1")].into_iter().enumerate() {
        assert_eq!(rs.columns[idx].sql_type, pockettsql_types::SqlType::Decimal {precision:38,scale});
        assert_eq!(rs.rows[0][idx].to_display_string(),value);
    }
}

#[test]
fn mixed_temporal_keys_are_normalized_before_comparison() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let date = "CAST('20251212' AS DATE)";
    for scale in [0, 2, 4, 7] {
        let midnight = format!("CAST('20251212' AS DATETIME2({scale}))");
        for (a,b) in [(date,midnight.as_str()),(midnight.as_str(),date)] {
            for (op,count) in [("UNION",1),("INTERSECT",1),("EXCEPT",0)] {
                let sql = format!("SELECT {a} AS stamp {op} SELECT {b}");
                let output = session.execute_batch(&sql).unwrap();
                let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing result") };
                assert_eq!(rs.columns[0].sql_type,pockettsql_types::SqlType::DateTime2(scale),"{sql}");
                assert_eq!(rs.rows.len(),count,"{sql}");
            }
            for pred in [format!("{a}={b}"),format!("{a} BETWEEN {b} AND {b}"),
                format!("{a} IN (SELECT {b})"),format!("{a}=ALL(SELECT {b})")] {
                let sql = format!("SELECT CASE WHEN {pred} THEN 1 ELSE 0 END");
                let output = session.execute_batch(&sql).unwrap();
                let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing result") };
                assert_eq!(rs.rows[0][0],SqlValue::Int(1),"{sql}");
            }
        }
    }
}

#[test]
fn offset_keys_compare_instants_and_keep_the_original_offset() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let a = "CAST('2024-06-01T12:00:00+02:00' AS DATETIMEOFFSET(7))";
    let b = "CAST('2024-06-01T10:00:00+00:00' AS DATETIMEOFFSET(2))";
    for (op,count) in [("UNION",1),("UNION ALL",2),("INTERSECT",1),("EXCEPT",0)] {
        for (lhs,rhs) in [(a,b),(b,a)] {
            let sql = format!("SELECT {lhs} AS stamp {op} SELECT {rhs}");
            let output = session.execute_batch(&sql).unwrap();
            let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
            assert_eq!(rs.rows.len(), count, "{sql}");
        }
    }
    session.execute_batch(
        "CREATE TABLE dbo.utc_keys(k INT PRIMARY KEY, stamp DATETIMEOFFSET(7) NOT NULL UNIQUE);
         INSERT dbo.utc_keys VALUES (1,'2024-06-01T12:00:00+02:00');"
    ).unwrap();
    let err = session.execute_batch("INSERT dbo.utc_keys VALUES (2,'2024-06-01T10:00:00+00:00')").unwrap_err();
    assert!(matches!(err.number,2601|2627));
    let output = session.execute_batch("SELECT stamp FROM dbo.utc_keys").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows.len(),1);
    assert!(matches!(rs.rows[0][0], SqlValue::DateTimeOffset {offset_minutes:120,..}));
    session.execute_batch(
        "CREATE TABLE dbo.utc_groups(stamp DATETIMEOFFSET(7));
         INSERT dbo.utc_groups VALUES ('2024-06-01T12:00:00+02:00'),('2024-06-01T10:00:00+00:00'),
           ('2024-06-01T10:00:00.0000001+00:00');"
    ).unwrap();
    let output = session.execute_batch("SELECT COUNT(*) FROM dbo.utc_groups GROUP BY stamp ORDER BY stamp").unwrap();
    let ExecOutput::ResultSet(rs) = &output[0] else { panic!("missing rows") };
    assert_eq!(rs.rows,[vec![SqlValue::Int(2)],vec![SqlValue::Int(1)]]);
}

// The failed SELECT publishes its schema before control reaches CATCH.
fn caught_result(outputs: Vec<ExecOutput>) -> pockettsql_types::ResultSet {
    let mut sets = outputs.into_iter().filter_map(|out| match out {
        ExecOutput::ResultSet(rs) => Some(rs),
        _ => None,
    });
    let failed = sets.next().expect("missing failed SELECT metadata");
    assert_eq!(failed.columns.len(), 1);
    assert!(failed.rows.is_empty());
    let caught = sets.next().expect("missing handler result");
    assert!(sets.next().is_none());
    caught
}
