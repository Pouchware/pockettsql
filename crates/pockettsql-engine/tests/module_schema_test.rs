//! Names without a schema inside a module of another schema, as measured on
//! SQL Server 2022, and functions that take the name of a table.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    for sql in ["CREATE SCHEMA zq", "CREATE TABLE zq.t1 (a int); INSERT zq.t1 VALUES (1)", "CREATE TABLE dbo.t1 (a int); INSERT dbo.t1 VALUES (2)",
        "CREATE TABLE zq.t2 (a int); INSERT zq.t2 VALUES (5)", "CREATE TABLE dbo.t3 (a int); INSERT dbo.t3 VALUES (7)"] {
        s.execute_batch(sql).unwrap();
    }
    s
}

fn numbers(s: &mut Session, sql: &str) -> Vec<i64> {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    out.into_iter().flat_map(|o| match o {
        ExecOutput::ResultSet(r) => r.rows,
        ExecOutput::Error(e) => panic!("{sql}: {e:?}"),
        _ => Vec::new(),
    }).flatten().map(|value| match value { SqlValue::Null => -1, v => v.as_i64().unwrap().unwrap() }).collect()
}

fn error(s: &mut Session, sql: &str) -> i32 {
    match s.execute_batch(sql) {
        Err(e) => e.number,
        Ok(out) => out.iter().find_map(|o| match o { ExecOutput::Error(e) => Some(e.number), _ => None })
            .unwrap_or_else(|| panic!("{sql}: no error")),
    }
}

#[test]
fn queries_look_in_the_schema_of_the_module_first() {
    let mut s = session();
    for (create, run, expected) in [
        ("CREATE VIEW zq.v1 AS SELECT a FROM t1", "SELECT a FROM zq.v1", vec![1]),
        ("CREATE VIEW dbo.v2 AS SELECT v.a, t.a AS b FROM zq.v1 v CROSS JOIN t1 t", "SELECT a, b FROM v2", vec![1, 2]),
        ("CREATE PROC zq.p1 AS SELECT a FROM t1; SELECT a FROM t2; SELECT a FROM t3; SELECT a FROM v1", "EXEC zq.p1", vec![1, 5, 7, 1]),
        ("CREATE PROC zq.p2 AS DECLARE @x int = (SELECT MAX(a) FROM t2); SET @x += (SELECT a FROM t1); IF EXISTS (SELECT 1 FROM t1 WHERE a = 1) SELECT @x; SELECT @x = a FROM t2; SELECT @x",
            "EXEC zq.p2", vec![6, 5]),
        ("CREATE PROC zq.p3 AS WITH t3 AS (SELECT a + 1 AS a FROM t1) SELECT a FROM t3; SELECT a INTO #t1 FROM t1; SELECT a FROM #t1", "EXEC zq.p3", vec![2, 1]),
        ("CREATE FUNCTION zq.f1() RETURNS int AS BEGIN RETURN (SELECT MAX(a) FROM t2) END", "SELECT zq.f1()", vec![5]),
        ("CREATE FUNCTION zq.f2(@n int) RETURNS int AS BEGIN DECLARE @r int; SELECT @r = MAX(a) FROM t1; WHILE @n > 0 SELECT @r += 1, @n -= 1; RETURN @r END",
            "SELECT zq.f2(3)", vec![4]),
        ("CREATE FUNCTION zq.f3() RETURNS TABLE AS RETURN SELECT a FROM t1", "SELECT a FROM zq.f3()", vec![1]),
        ("CREATE FUNCTION zq.f4() RETURNS @r TABLE (a int) AS BEGIN INSERT @r SELECT a FROM t2; RETURN END", "SELECT a FROM zq.f4()", vec![5]),
        ("CREATE PROC zq.p4 AS SELECT a FROM f3(); DECLARE c CURSOR LOCAL FOR SELECT a FROM t2; OPEN c; FETCH c", "EXEC zq.p4", vec![1, 5, 1]),
        ("CREATE PROC zq.p5 AS INSERT t1 VALUES (3); UPDATE t1 SET a = 4 WHERE a = 3; DELETE t1 WHERE a = 1; MERGE t2 USING t1 ON t1.a = 4 WHEN MATCHED THEN UPDATE SET a = 9;",
            "EXEC zq.p5; SELECT a FROM zq.t1; SELECT a FROM dbo.t1; SELECT a FROM zq.t2", vec![4, 2, 9]),
        ("CREATE TRIGGER zq.tr ON zq.t2 AFTER INSERT AS SELECT a FROM t1", "INSERT zq.t2 VALUES (0)", vec![4]),
        ("CREATE SEQUENCE zq.s1 AS int START WITH 8", "SELECT 0", vec![0]),
        ("CREATE PROC zq.p6 AS SELECT NEXT VALUE FOR s1", "EXEC zq.p6", vec![8]),
        ("CREATE SYNONYM zq.sy FOR dbo.t3", "SELECT 0", vec![0]),
        ("CREATE PROC zq.p7 AS SELECT a FROM sy", "EXEC zq.p7", vec![7]),
    ] {
        s.execute_batch(create).unwrap_or_else(|e| panic!("{create}: {e:?}"));
        assert_eq!(numbers(&mut s, run), expected, "{create}");
    }
}

#[test]
fn other_statements_look_only_in_dbo() {
    let mut s = session();
    s.execute_batch("CREATE PROC zq.inner1 AS SELECT 1").unwrap();
    for (body, number) in [
        ("EXEC inner1", 2812), ("EXEC ('SELECT a FROM t2')", 208), ("EXEC sp_executesql N'SELECT a FROM t2'", 208),
        ("TRUNCATE TABLE t2", 4701), ("DROP TABLE t2", 3701),
    ] {
        s.execute_batch(&format!("CREATE OR ALTER PROC zq.p AS {body}")).unwrap();
        assert_eq!(error(&mut s, "EXEC zq.p"), number, "{body}");
    }
    s.execute_batch("CREATE OR ALTER PROC zq.p AS EXEC dbo.q").unwrap();
    s.execute_batch("CREATE PROC dbo.q AS SELECT a FROM t1").unwrap();
    assert_eq!(numbers(&mut s, "EXEC zq.p"), [2]);
    s.execute_batch("CREATE OR ALTER PROC zq.p AS SELECT OBJECT_ID('t2'), COL_LENGTH('t2', 'a')").unwrap();
    assert_eq!(numbers(&mut s, "EXEC zq.p"), [-1, -1]);
}

#[test]
fn functions_accept_every_form_of_a_table_name() {
    let mut s = session();
    s.execute_batch("CREATE TABLE [m g] (a int IDENTITY(5, 3), b nvarchar(7)); INSERT [m g] (b) VALUES ('x'), ('y')").unwrap();
    s.execute_batch("CREATE TABLE #m (a int IDENTITY(9, 2), b nvarchar(7)); INSERT #m (b) VALUES ('x'), ('y')").unwrap();
    for name in ["[dbo].[m g]", "[m g]", "\"dbo\".\"m g\"", "m g", "master..[m g]"] {
        assert_eq!(numbers(&mut s, &format!(
            "SELECT IDENT_CURRENT('{name}'), IDENT_SEED('{name}'), IDENT_INCR('{name}'), COL_LENGTH('{name}', 'b')")), [8, 5, 3, 14], "{name}");
    }
    assert_eq!(numbers(&mut s, "SELECT HAS_PERMS_BY_NAME('[dbo].[m g]', 'OBJECT', 'SELECT'), HAS_PERMS_BY_NAME('[m h]', 'OBJECT', 'SELECT')"), [1, 0]);
    assert_eq!(numbers(&mut s, "DECLARE @o nvarchar(128) = N'sys.all_columns'; SELECT HAS_PERMS_BY_NAME(@o, 'OBJECT', 'SELECT'),
        HAS_PERMS_BY_NAME('master.sys.objects', 'OBJECT', 'SELECT'), HAS_PERMS_BY_NAME('sp_help', 'OBJECT', 'EXECUTE'),
        HAS_PERMS_BY_NAME('INFORMATION_SCHEMA.TABLES', 'OBJECT', 'SELECT'), HAS_PERMS_BY_NAME('#m', 'OBJECT', 'SELECT'),
        HAS_PERMS_BY_NAME('#none', 'OBJECT', 'SELECT'), HAS_PERMS_BY_NAME('', 'OBJECT', 'SELECT'),
        HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW SERVER STATE'), HAS_PERMS_BY_NAME('dbo', 'SCHEMA', 'ALTER')"), [1, 1, 1, 1, 1, 0, -1, 1, 1]);
    s.execute_batch("CREATE UNIQUE INDEX ix ON [m g] (b)").unwrap();
    assert_eq!(numbers(&mut s, "SELECT LEN(INDEX_COL('[dbo].[m g]', 2, 1)), LEN(INDEX_COL('[m g]', 2, 2))"), [1, -1]);
    assert_eq!(numbers(&mut s, "SELECT IDENT_CURRENT('#m'), IDENT_SEED('tempdb..#m'), IDENT_INCR('#m'), COL_LENGTH('tempdb..#m', 'b'), COL_LENGTH('#m', 'b')"),
        [11, 9, 2, 14, -1]);
    assert_eq!(numbers(&mut s, "SELECT COL_LENGTH('zq.t9', 'a'), IDENT_CURRENT('zq.[m g]'), COL_LENGTH('sys.objects', 'name'), COL_LENGTH('t1', '[a]')"),
        [-1, -1, 256, -1]);
}

#[test]
fn merge_needs_a_semicolon() {
    let mut s = session();
    let merge = "MERGE zq.t1 AS t USING dbo.t1 AS s ON t.a = s.a WHEN NOT MATCHED THEN INSERT VALUES (s.a)";
    for sql in [merge.to_owned(), format!("{merge} SELECT 1"), format!("IF 1 = 1 {merge}"), format!("BEGIN {merge} END"),
        format!("CREATE PROC p AS {merge}"), format!("EXEC sp_executesql N'{merge} -- ;'")] {
        assert_eq!(error(&mut s, &sql), 10713, "{sql}");
    }
    assert_eq!(error(&mut s, &format!("{merge} foo")), 102);
    s.execute_batch(&format!("{merge}\n;")).unwrap();
    assert_eq!(numbers(&mut s, "SELECT a FROM zq.t1"), [1, 2]);
}

#[test]
fn create_default_and_rule_binding_and_enforcement() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.Items (id INT PRIMARY KEY, qty INT, status INT);").unwrap();
    s.execute_batch("CREATE DEFAULT dbo.df_qty AS 42;").unwrap();
    s.execute_batch("CREATE RULE dbo.rl_pos AS @val > 0 AND @val <= 100;").unwrap();
    assert_eq!(
        numbers(
            &mut s,
            "SELECT CASE WHEN OBJECT_ID('dbo.df_qty', 'D') IS NOT NULL THEN 1 ELSE 0 END,
                    CASE WHEN OBJECT_ID('dbo.rl_pos', 'R') IS NOT NULL THEN 1 ELSE 0 END"
        ),
        [1, 1]
    );
    s.execute_batch(
        "EXEC sp_bindefault 'dbo.df_qty', 'dbo.Items.qty';
         EXEC sp_bindrule 'dbo.rl_pos', 'dbo.Items.qty';
         INSERT INTO dbo.Items (id, status) VALUES (1, 1);",
    )
    .unwrap();
    assert_eq!(numbers(&mut s, "SELECT qty FROM dbo.Items WHERE id = 1"), [42]);
    // Catalog views expose real module IDs on sys.columns and hide synthetic constraints (#11).
    assert_eq!(
        numbers(
            &mut s,
            "SELECT CASE WHEN c.default_object_id = OBJECT_ID('dbo.df_qty', 'D') THEN 1 ELSE 0 END,
                    CASE WHEN c.rule_object_id = OBJECT_ID('dbo.rl_pos', 'R') THEN 1 ELSE 0 END,
                    (SELECT COUNT(*) FROM sys.default_constraints WHERE name LIKE '__pql_df_bind_%'),
                    (SELECT COUNT(*) FROM sys.check_constraints WHERE name LIKE '__pql_rl_bind_%'),
                    (SELECT COUNT(*) FROM sys.objects WHERE name LIKE '__pql_df_bind_%' OR name LIKE '__pql_rl_bind_%')
             FROM sys.columns c
             WHERE c.object_id = OBJECT_ID('dbo.Items') AND c.name = 'qty'"
        ),
        [1, 1, 0, 0, 0]
    );
    // DROP DEFAULT / DROP RULE while bound fails with Msg 3716 (#11).
    assert_eq!(error(&mut s, "DROP DEFAULT dbo.df_qty"), 3716);
    assert_eq!(error(&mut s, "DROP RULE dbo.rl_pos"), 3716);
    // Rule rejects invalid values (qty <= 0 or qty > 100).
    assert_eq!(error(&mut s, "INSERT INTO dbo.Items (id, qty, status) VALUES (2, 0, 1)"), 547);
    assert_eq!(error(&mut s, "INSERT INTO dbo.Items (id, qty, status) VALUES (2, 101, 1)"), 547);
    s.execute_batch("INSERT INTO dbo.Items (id, qty, status) VALUES (2, 100, 1)").unwrap();
    // Unbind removes enforcement and default.
    s.execute_batch(
        "EXEC sp_unbindrule 'dbo.Items.qty';
         EXEC sp_unbindefault 'dbo.Items.qty';
         INSERT INTO dbo.Items (id, qty, status) VALUES (3, -5, 1);
         INSERT INTO dbo.Items (id, status) VALUES (4, 1);",
    )
    .unwrap();
    assert_eq!(numbers(&mut s, "SELECT qty FROM dbo.Items WHERE id IN (3, 4) ORDER BY id"), [-5, -1]);
    assert_eq!(
        numbers(
            &mut s,
            "SELECT default_object_id, rule_object_id FROM sys.columns
             WHERE object_id = OBJECT_ID('dbo.Items') AND name = 'qty'"
        ),
        [0, 0]
    );
    // Drop default & rule after unbind succeeds.
    s.execute_batch("DROP DEFAULT dbo.df_qty; DROP RULE dbo.rl_pos; DROP DEFAULT IF EXISTS dbo.df_qty; DROP RULE IF EXISTS dbo.rl_pos;").unwrap();
    assert_eq!(
        numbers(
            &mut s,
            "SELECT CASE WHEN OBJECT_ID('dbo.df_qty') IS NULL THEN 1 ELSE 0 END,
                    CASE WHEN OBJECT_ID('dbo.rl_pos') IS NULL THEN 1 ELSE 0 END"
        ),
        [1, 1]
    );
}

#[test]
fn default_and_rule_security_isolation_and_edge_cases() {
    use pockettsql_engine::{RpcCall, RpcParam};
    use pockettsql_types::SqlType;

    let mut s = session();
    s.execute_batch("CREATE DATABASE testdb;").unwrap();
    s.execute_batch("USE testdb;").unwrap();
    s.execute_batch("CREATE TABLE dbo.Items (id INT PRIMARY KEY, qty INT, label NVARCHAR(50));").unwrap();
    s.execute_batch("CREATE TABLE dbo.Other (id INT PRIMARY KEY, qty INT);").unwrap();
    s.execute_batch("CREATE TABLE dbo.[t]]1] (id INT PRIMARY KEY, [c]]1] INT);").unwrap();
    s.execute_batch("CREATE DEFAULT dbo.df_qty AS 7;").unwrap();
    s.execute_batch("CREATE RULE dbo.rl_pos AS @v > 0;").unwrap();

    // #1: SQL injection in sp_unbindefault/sp_bindefault is blocked and does not drop Items.
    let err_sqli = error(&mut s, "EXEC sp_unbindefault 'dbo.Items.x]; DROP TABLE Items; --'");
    assert_eq!(err_sqli, 15253);
    assert_eq!(numbers(&mut s, "SELECT CASE WHEN OBJECT_ID('dbo.Items', 'U') IS NOT NULL THEN 1 ELSE 0 END"), [1]);
    assert_eq!(error(&mut s, "EXEC sp_unbindefault 'dbo.Items.nonexistent_col'"), 15148);
    assert_eq!(error(&mut s, "EXEC sp_unbindrule 'dbo.Items.nonexistent_col'"), 15148);

    // #1: Bracketed identifiers containing ']' work safely without SQLi.
    s.execute_batch("EXEC sp_bindefault 'dbo.df_qty', 'dbo.[t]]1].[c]]1]';").unwrap();
    s.execute_batch("EXEC sp_bindrule 'dbo.rl_pos', 'dbo.[t]]1].[c]]1]';").unwrap();
    s.execute_batch("INSERT INTO dbo.[t]]1] (id) VALUES (1);").unwrap();
    assert_eq!(numbers(&mut s, "SELECT [c]]1] FROM dbo.[t]]1] WHERE id = 1"), [7]);
    assert_eq!(error(&mut s, "INSERT INTO dbo.[t]]1] (id, [c]]1]) VALUES (2, -1)"), 547);
    s.execute_batch("EXEC sp_unbindrule 'dbo.[t]]1].[c]]1]'; EXEC sp_unbindefault 'dbo.[t]]1].[c]]1]';").unwrap();

    // #1: Unprivileged user cannot bind, unbind, or drop defaults/rules.
    s.execute_batch("CREATE USER lowpriv WITHOUT LOGIN;").unwrap();
    s.execute_batch("EXECUTE AS USER = 'lowpriv';").unwrap();
    assert_eq!(error(&mut s, "EXEC sp_bindefault 'dbo.df_qty', 'dbo.Items.qty'"), 1088);
    assert_eq!(error(&mut s, "EXEC sp_unbindefault 'dbo.Items.qty'"), 1088);
    assert_eq!(error(&mut s, "EXEC sp_bindrule 'dbo.rl_pos', 'dbo.Items.qty'"), 1088);
    assert_eq!(error(&mut s, "EXEC sp_unbindrule 'dbo.Items.qty'"), 1088);
    // #8: Unauthorized DROP DEFAULT / DROP RULE returns Msg 3701 (not 262).
    assert_eq!(error(&mut s, "DROP DEFAULT dbo.df_qty"), 3701);
    assert_eq!(error(&mut s, "DROP RULE dbo.rl_pos"), 3701);
    s.execute_batch("REVERT;").unwrap();

    // #4: Binding the same default & rule to two tables with the same column name succeeds (no Msg 2714).
    s.execute_batch(
        "EXEC sp_bindefault 'dbo.df_qty', 'dbo.Items.qty';
         EXEC sp_bindefault 'dbo.df_qty', 'dbo.Other.qty';
         EXEC sp_bindrule 'dbo.rl_pos', 'dbo.Items.qty';
         EXEC sp_bindrule 'dbo.rl_pos', 'dbo.Other.qty';
         INSERT INTO dbo.Items (id) VALUES (1);
         INSERT INTO dbo.Other (id) VALUES (1);",
    )
    .unwrap();
    assert_eq!(numbers(&mut s, "SELECT qty FROM dbo.Items WHERE id = 1"), [7]);
    assert_eq!(numbers(&mut s, "SELECT qty FROM dbo.Other WHERE id = 1"), [7]);
    assert_eq!(error(&mut s, "INSERT INTO dbo.Other (id, qty) VALUES (2, 0)"), 547);

    // #10: Failed rebind restores prior binding atomically.
    s.execute_batch("CREATE DEFAULT dbo.df_bad AS dbo.missing_fn();").unwrap();
    assert!(s.execute_batch("EXEC sp_bindefault 'dbo.df_bad', 'dbo.Items.qty';").is_err());
    s.execute_batch("INSERT INTO dbo.Items (id) VALUES (2);").unwrap();
    assert_eq!(numbers(&mut s, "SELECT qty FROM dbo.Items WHERE id = 2"), [7]);
    s.execute_batch("DROP DEFAULT dbo.df_bad;").unwrap();

    // #11: Dropping a table clears its bindings so DROP DEFAULT/RULE succeeds once all tables drop/unbind.
    s.execute_batch("DROP TABLE dbo.Other;").unwrap();
    assert_eq!(error(&mut s, "DROP DEFAULT dbo.df_qty"), 3716); // Still bound on dbo.Items
    s.execute_batch("EXEC sp_unbindefault 'dbo.Items.qty'; EXEC sp_unbindrule 'dbo.Items.qty';").unwrap();

    // #9: Lexer-based extract_as_expr and substitute_rule_var handle comments, brackets, @@sysvars, quotes.
    s.execute_batch("CREATE SCHEMA [as];").unwrap();
    s.execute_batch("CREATE DEFAULT [as].df1 AS 11;").unwrap();
    s.execute_batch("CREATE DEFAULT dbo.[as] AS 22;").unwrap();
    s.execute_batch("CREATE DEFAULT dbo.df_cmt1 /* as */ AS 33;").unwrap();
    s.execute_batch("CREATE DEFAULT dbo.df_cmt2 -- as\nAS 44;").unwrap();
    s.execute_batch("CREATE RULE dbo.rl_sysvar AS @v > -@@SPID;").unwrap();
    s.execute_batch("CREATE RULE dbo.rl_cmt AS -- don't\n@v > 0;").unwrap();
    s.execute_batch("CREATE RULE dbo.rl_str AS @v <> N'don''t @v';").unwrap();
    s.execute_batch("EXEC sp_bindefault '[as].df1', 'dbo.Items.qty'; INSERT INTO dbo.Items (id) VALUES (10);").unwrap();
    s.execute_batch("EXEC sp_bindefault 'dbo.[as]', 'dbo.Items.qty'; INSERT INTO dbo.Items (id) VALUES (11);").unwrap();
    s.execute_batch("EXEC sp_bindefault 'dbo.df_cmt1', 'dbo.Items.qty'; INSERT INTO dbo.Items (id) VALUES (12);").unwrap();
    s.execute_batch("EXEC sp_bindefault 'dbo.df_cmt2', 'dbo.Items.qty'; INSERT INTO dbo.Items (id) VALUES (13);").unwrap();
    assert_eq!(numbers(&mut s, "SELECT qty FROM dbo.Items WHERE id BETWEEN 10 AND 13 ORDER BY id"), [11, 22, 33, 44]);
    s.execute_batch("EXEC sp_bindrule 'dbo.rl_sysvar', 'dbo.Items.qty'; INSERT INTO dbo.Items (id, qty) VALUES (14, 1);").unwrap();
    s.execute_batch("EXEC sp_bindrule 'dbo.rl_cmt', 'dbo.Items.qty';").unwrap();
    assert_eq!(error(&mut s, "INSERT INTO dbo.Items (id, qty) VALUES (15, 0)"), 547);
    s.execute_batch("EXEC sp_bindrule 'dbo.rl_str', 'dbo.Items.label';").unwrap();
    assert_eq!(error(&mut s, "INSERT INTO dbo.Items (id, qty, label) VALUES (16, 1, N'don''t @v')"), 547);
    s.execute_batch("INSERT INTO dbo.Items (id, qty, label) VALUES (16, 1, N'ok');").unwrap();
    s.execute_batch(
        "EXEC sp_unbindefault 'dbo.Items.qty';
         EXEC sp_unbindrule 'dbo.Items.qty';
         EXEC sp_unbindrule 'dbo.Items.label';",
    )
    .unwrap();

    // #8: Schema validation (Msg 2760), catalog scope, cross-object collision, DROP mismatches.
    assert_eq!(error(&mut s, "CREATE DEFAULT nonexistent_schema.df AS 1"), 2760);
    assert_eq!(numbers(&mut s, "SELECT COUNT(*) FROM sys.schemas WHERE name = 'nonexistent_schema'"), [0]);
    assert!(s.execute_batch("CREATE DEFAULT master.dbo.df_cross AS 1").is_err());
    assert!(s.execute_batch("DROP DEFAULT master.dbo.df_qty").is_err());
    s.execute_batch("CREATE SEQUENCE dbo.my_seq AS INT START WITH 1;").unwrap();
    assert_eq!(error(&mut s, "CREATE DEFAULT dbo.my_seq AS 1"), 2714);
    assert_eq!(error(&mut s, "CREATE RULE dbo.my_seq AS @v > 0"), 2714);
    assert_eq!(error(&mut s, "DROP FUNCTION dbo.df_qty"), 3705);
    assert_eq!(error(&mut s, "DROP TABLE dbo.df_qty"), 3705);
    assert_eq!(error(&mut s, "DROP FUNCTION dbo.rl_pos"), 3705);
    assert_eq!(error(&mut s, "EXEC dbo.df_qty"), 2809);
    assert_eq!(error(&mut s, "DROP DEFAULT dbo.no_such_default"), 3701);
    assert_eq!(error(&mut s, "DROP RULE dbo.no_such_rule"), 3701);

    // #13: CREATE DEFAULT / CREATE RULE must be batch-only (Msg 111 / Msg 156).
    assert_eq!(error(&mut s, "SELECT 1; CREATE DEFAULT dbo.df_late AS 1"), 111);
    assert_eq!(error(&mut s, "SELECT 1; CREATE RULE dbo.rl_late AS @v > 0"), 111);
    assert_eq!(error(&mut s, "IF 1 = 1 CREATE DEFAULT dbo.df_if AS 1"), 156);
    assert_eq!(error(&mut s, "BEGIN CREATE RULE dbo.rl_blk AS @v > 0 END"), 156);
    assert!(s.execute_batch("CREATE DEFAULT dbo.df_trail AS 1; SELECT 1;").is_err());
    assert!(s.execute_batch("CREATE RULE dbo.rl_trail AS @v > 0; SELECT 1;").is_err());

    // #14: NULL parameters rejected explicitly (never stringified to "NULL").
    assert_eq!(error(&mut s, "EXEC sp_bindefault NULL, 'dbo.Items.qty'"), 15004);
    assert_eq!(error(&mut s, "EXEC sp_bindefault 'dbo.df_qty', NULL"), 15004);
    assert_eq!(error(&mut s, "EXEC sp_unbindefault NULL"), 15004);
    assert_eq!(error(&mut s, "EXEC sp_bindrule NULL, 'dbo.Items.qty'"), 15004);
    assert_eq!(error(&mut s, "EXEC sp_unbindrule NULL"), 15004);

    // #2: SET IMPLICIT_TRANSACTIONS ON opens implicit tx for CREATE/DROP DEFAULT & RULE.
    s.execute_batch("SET IMPLICIT_TRANSACTIONS ON;").unwrap();
    s.execute_batch("CREATE DEFAULT dbo.df_imp AS 99;").unwrap();
    assert_eq!(numbers(&mut s, "SELECT @@TRANCOUNT"), [1]);
    s.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(numbers(&mut s, "SELECT CASE WHEN OBJECT_ID('dbo.df_imp', 'D') IS NULL THEN 1 ELSE 0 END"), [1]);
    s.execute_batch("DROP DEFAULT dbo.df_qty;").unwrap();
    assert_eq!(numbers(&mut s, "SELECT @@TRANCOUNT"), [1]);
    s.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(numbers(&mut s, "SELECT CASE WHEN OBJECT_ID('dbo.df_qty', 'D') IS NOT NULL THEN 1 ELSE 0 END"), [1]);
    s.execute_batch("SET IMPLICIT_TRANSACTIONS OFF;").unwrap();

    // #2 & #3: READ_ONLY database blocks DROP DEFAULT/RULE, direct wire RPC, and cross-DB EXEC.
    s.execute_batch("ALTER DATABASE testdb SET READ_ONLY;").unwrap();
    assert_eq!(error(&mut s, "DROP DEFAULT dbo.df_qty"), 3906);
    assert_eq!(error(&mut s, "DROP RULE dbo.rl_pos"), 3906);
    assert_eq!(error(&mut s, "CREATE DEFAULT dbo.df_ro AS 1"), 3906);
    assert_eq!(error(&mut s, "CREATE RULE dbo.rl_ro AS @v > 0"), 3906);
    // Direct wire RPC on READ_ONLY DB:
    let rpc_err = s
        .execute_rpc(RpcCall {
            proc_name: "sp_bindefault".into(),
            proc_id: None,
            params: vec![
                RpcParam::simple(None, SqlValue::String("dbo.df_qty".into()), SqlType::NVarChar(None), false),
                RpcParam::simple(None, SqlValue::String("dbo.Items.qty".into()), SqlType::NVarChar(None), false),
            ],
        })
        .unwrap_err();
    assert_eq!(rpc_err.number, 3906);
    let rpc_unbind_err = s
        .execute_rpc(RpcCall {
            proc_name: "sp_unbindefault".into(),
            proc_id: None,
            params: vec![RpcParam::simple(
                None,
                SqlValue::String("dbo.Items.qty".into()),
                SqlType::NVarChar(None),
                false,
            )],
        })
        .unwrap_err();
    assert_eq!(rpc_unbind_err.number, 3906);
    // Cross-DB EXEC from writable master into READ_ONLY testdb:
    s.execute_batch("USE master;").unwrap();
    assert_eq!(error(&mut s, "EXEC testdb.dbo.sp_bindefault 'dbo.df_qty', 'dbo.Items.qty'"), 3906);
    assert_eq!(error(&mut s, "EXEC testdb.dbo.sp_unbindefault 'dbo.Items.qty'"), 3906);
}

#[test]
fn temp_table_ignore_dup_key_and_transactional_statistics_rollback() {
    let mut s = session();
    s.execute_batch(
        "CREATE TABLE #t (k INT, v INT);
         CREATE UNIQUE INDEX ux_k ON #t(k);
         INSERT #t VALUES (1, 10);",
    )
    .unwrap();
    // Duplicate key initially fails with 2601.
    assert_eq!(error(&mut s, "INSERT #t VALUES (1, 20)"), 2601);

    // #5: Rolled-back ALTER INDEX SET (IGNORE_DUP_KEY = ON) reverts cleanly (no desync).
    s.execute_batch("BEGIN TRAN; ALTER INDEX ux_k ON #t SET (IGNORE_DUP_KEY = ON); ROLLBACK;").unwrap();
    assert_eq!(
        numbers(
            &mut s,
            "SELECT CAST(ignore_dup_key AS INT) FROM tempdb.sys.indexes
             WHERE object_id = OBJECT_ID('tempdb..#t') AND name = 'ux_k'"
        ),
        [0]
    );
    assert_eq!(error(&mut s, "INSERT #t VALUES (1, 20)"), 2601);
    // Subsequent committed ON actually takes effect.
    s.execute_batch("ALTER INDEX ux_k ON #t SET (IGNORE_DUP_KEY = ON); INSERT #t VALUES (1, 20), (2, 30);")
        .unwrap();
    assert_eq!(numbers(&mut s, "SELECT v FROM #t ORDER BY k"), [10, 30]);
    assert_eq!(
        numbers(
            &mut s,
            "SELECT CAST(ignore_dup_key AS INT) FROM tempdb.sys.indexes
             WHERE object_id = OBJECT_ID('tempdb..#t') AND name = 'ux_k'"
        ),
        [1]
    );
    // Reverse: rolled-back OFF keeps ON active, then committed OFF restores 2601.
    s.execute_batch("BEGIN TRAN; ALTER INDEX ux_k ON #t SET (IGNORE_DUP_KEY = OFF); ROLLBACK;").unwrap();
    s.execute_batch("INSERT #t VALUES (2, 99);").unwrap();
    assert_eq!(numbers(&mut s, "SELECT v FROM #t ORDER BY k"), [10, 30]);
    s.execute_batch("ALTER INDEX ux_k ON #t SET (IGNORE_DUP_KEY = OFF);").unwrap();
    assert_eq!(error(&mut s, "INSERT #t VALUES (2, 40)"), 2601);
    // SAVE TRAN rollback of IGNORE_DUP_KEY + ALTER TABLE rebuild does not resurrect rolled-back ON.
    s.execute_batch("BEGIN TRAN; SAVE TRAN sp1; ALTER INDEX ux_k ON #t SET (IGNORE_DUP_KEY = ON); ROLLBACK TRAN sp1; COMMIT;").unwrap();
    s.execute_batch("ALTER TABLE #t ADD w INT NULL;").unwrap();
    assert_eq!(error(&mut s, "INSERT #t (k, v) VALUES (2, 50)"), 2601);

    // Transactional CREATE STATISTICS on #temp rolls back cleanly & is visible in tempdb.sys.stats (#15b).
    s.execute_batch("BEGIN TRAN; CREATE STATISTICS st_v ON #t(v); ROLLBACK;").unwrap();
    assert_eq!(
        numbers(
            &mut s,
            "SELECT COUNT(*) FROM tempdb.sys.stats
             WHERE object_id = OBJECT_ID('tempdb..#t') AND name = 'st_v'"
        ),
        [0]
    );
    // Since the CREATE rolled back, creating st_v again succeeds (no 1927 duplicate).
    s.execute_batch("CREATE STATISTICS st_v ON #t(v);").unwrap();
    assert_eq!(
        numbers(
            &mut s,
            "SELECT COUNT(*) FROM tempdb.sys.stats
             WHERE object_id = OBJECT_ID('tempdb..#t') AND name = 'st_v' AND user_created = 1"
        ),
        [1]
    );
    assert_eq!(error(&mut s, "CREATE STATISTICS st_v ON #t(v)"), 1927);
    // Transactional DROP STATISTICS rolls back cleanly too.
    s.execute_batch("BEGIN TRAN; DROP STATISTICS #t.st_v; ROLLBACK;").unwrap();
    assert_eq!(error(&mut s, "CREATE STATISTICS st_v ON #t(v)"), 1927);
    s.execute_batch("DROP STATISTICS #t.st_v;").unwrap();
    assert_eq!(
        numbers(
            &mut s,
            "SELECT COUNT(*) FROM tempdb.sys.stats
             WHERE object_id = OBJECT_ID('tempdb..#t') AND name = 'st_v'"
        ),
        [0]
    );

    // #15a: Unnamed PK/UQ constraints raise Msg 1979 on ALTER INDEX ALL SET (IGNORE_DUP_KEY = ON).
    s.execute_batch("CREATE TABLE #tpk (k INT PRIMARY KEY, u INT); CREATE UNIQUE INDEX ux_u ON #tpk(u);").unwrap();
    assert_eq!(error(&mut s, "ALTER INDEX ALL ON #tpk SET (IGNORE_DUP_KEY = ON)"), 1979);
    s.execute_batch("CREATE TABLE #tuq (k INT, UNIQUE (k));").unwrap();
    assert_eq!(error(&mut s, "ALTER INDEX ALL ON #tuq SET (IGNORE_DUP_KEY = ON)"), 1979);

    // #6: DROP TABLE #t cleans temp.__pql_temp_stats (and rolls back cleanly), and sp_reset_connection cleans it too.
    s.execute_batch("CREATE STATISTICS st_re ON #t(v);").unwrap();
    s.execute_batch("BEGIN TRAN; DROP TABLE #t; ROLLBACK;").unwrap();
    assert_eq!(error(&mut s, "CREATE STATISTICS st_re ON #t(v)"), 1927);
    s.execute_batch("DROP TABLE #t;").unwrap();
    s.execute_batch("CREATE TABLE #t2 (v INT); CREATE STATISTICS st_reset ON #t2(v);").unwrap();
    s.reset_connection(false).unwrap();
    // Second borrower reuses temp_counter = 1 (__tmp_1_t2) — must NOT collide with Msg 1927.
    s.execute_batch("CREATE TABLE #t2 (v INT); CREATE STATISTICS st_reset ON #t2(v);").unwrap();

    // #12: Non-sysadmin user and READ_ONLY database can run CREATE/DROP STATISTICS on #temp.
    s.execute_batch("CREATE DATABASE ro_stats_db;").unwrap();
    s.execute_batch("USE ro_stats_db;").unwrap();
    s.execute_batch("CREATE USER lowpriv WITHOUT LOGIN;").unwrap();
    s.execute_batch("EXECUTE AS USER = 'lowpriv';").unwrap();
    s.execute_batch("CREATE TABLE #u_tmp (v INT); CREATE STATISTICS st_u ON #u_tmp(v); DROP STATISTICS #u_tmp.st_u;").unwrap();
    s.execute_batch("REVERT;").unwrap();
    s.execute_batch("ALTER DATABASE ro_stats_db SET READ_ONLY;").unwrap();
    s.execute_batch("CREATE TABLE #ro_tmp (v INT); CREATE STATISTICS st_ro ON #ro_tmp(v); DROP STATISTICS #ro_tmp.st_ro;").unwrap();
}
