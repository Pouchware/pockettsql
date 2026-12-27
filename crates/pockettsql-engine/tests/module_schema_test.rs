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
    s.execute_batch(
        "CREATE TABLE dbo.Items (id INT PRIMARY KEY, qty INT, status INT);
         CREATE DEFAULT dbo.df_qty AS 42;
         CREATE RULE dbo.rl_pos AS @val > 0 AND @val <= 100;",
    )
    .unwrap();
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
    // Drop default & rule.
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
    // ALTER INDEX SET (IGNORE_DUP_KEY = ON) works on #temp and skips duplicates.
    s.execute_batch("ALTER INDEX ux_k ON #t SET (IGNORE_DUP_KEY = ON); INSERT #t VALUES (1, 20), (2, 30);")
        .unwrap();
    assert_eq!(numbers(&mut s, "SELECT v FROM #t ORDER BY k"), [10, 30]);
    // Turning it back OFF restores 2601.
    s.execute_batch("ALTER INDEX ux_k ON #t SET (IGNORE_DUP_KEY = OFF);").unwrap();
    assert_eq!(error(&mut s, "INSERT #t VALUES (2, 40)"), 2601);

    // Transactional CREATE STATISTICS on #temp rolls back cleanly.
    s.execute_batch("BEGIN TRAN; CREATE STATISTICS st_v ON #t(v); ROLLBACK;").unwrap();
    // Since the CREATE rolled back, creating st_v again succeeds (no 1927 duplicate).
    s.execute_batch("CREATE STATISTICS st_v ON #t(v);").unwrap();
    assert_eq!(error(&mut s, "CREATE STATISTICS st_v ON #t(v)"), 1927);
    // Transactional DROP STATISTICS rolls back cleanly too.
    s.execute_batch("BEGIN TRAN; DROP STATISTICS #t.st_v; ROLLBACK;").unwrap();
    assert_eq!(error(&mut s, "CREATE STATISTICS st_v ON #t(v)"), 1927);
    s.execute_batch("DROP STATISTICS #t.st_v;").unwrap();
}
