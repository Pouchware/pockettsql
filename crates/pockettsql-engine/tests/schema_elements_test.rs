//! CREATE SCHEMA with elements, RETURNS NULL ON NULL INPUT, DROP TYPE and
//! sys.sequences, as measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlError};

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

fn text(s: &mut Session, sql: &str) -> String {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    out.into_iter().flat_map(|o| match o {
        ExecOutput::ResultSet(r) => r.rows,
        ExecOutput::Error(e) => panic!("{sql}: {e:?}"),
        _ => Vec::new(),
    }).map(|row| row.iter().map(|v| if v.is_null() { "NULL".into() } else { v.to_display_string() }).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>().join(";")
}

fn errors(s: &mut Session, sql: &str) -> Vec<i32> {
    let first = match s.execute_batch(sql) {
        Err(e) => e,
        Ok(out) => out.into_iter().find_map(|o| match o { ExecOutput::Error(e) => Some(e), _ => None })
            .unwrap_or_else(|| panic!("{sql}: no error")),
    };
    std::iter::successors(Some(&first), |e: &&SqlError| e.trailing_info.as_deref()).map(|e| e.number).collect()
}

#[test]
fn elements_of_a_schema_find_each_other() {
    let mut s = session();
    s.execute_batch("CREATE SCHEMA s1 CREATE VIEW v1 AS SELECT a FROM t1 CREATE VIEW v2 AS SELECT a FROM v1
        CREATE TABLE t1 (a int REFERENCES t2) CREATE TABLE t2 (b int PRIMARY KEY) GRANT SELECT ON t1 TO public").unwrap();
    assert_eq!(text(&mut s, "INSERT s1.t2 VALUES (1); INSERT s1.t1 VALUES (1); SELECT * FROM s1.v2"), "1");
    assert_eq!(errors(&mut s, "INSERT s1.t1 VALUES (5)")[0], 547);
}

#[test]
fn a_failed_schema_leaves_nothing() {
    let mut s = session();
    for (elements, expected) in [
        ("CREATE TABLE a (x int) CREATE TABLE b (x int REFERENCES nosuch (y)) CREATE VIEW c AS SELECT x FROM a", vec![1767, 1750, 2759]),
        ("CREATE VIEW c AS SELECT x FROM b CREATE VIEW b AS SELECT x FROM a CREATE TABLE a (x int)", vec![208, 2759]),
        ("CREATE TABLE a (x int) CREATE TABLE a (x int)", vec![2714, 2759]),
    ] {
        assert_eq!(errors(&mut s, &format!("CREATE SCHEMA s2 {elements}")), expected, "{elements}");
        assert_eq!(text(&mut s, "SELECT SCHEMA_ID('s2'), COUNT(*) FROM sys.objects WHERE name IN ('a', 'b', 'c')"), "NULL 0", "{elements}");
    }
}

#[test]
fn a_function_can_skip_null_arguments() {
    let mut s = session();
    s.execute_batch("CREATE FUNCTION dbo.f (@a int, @b int = 5) RETURNS int WITH SCHEMABINDING, RETURNS NULL ON NULL INPUT AS BEGIN RETURN 7 END").unwrap();
    s.execute_batch("CREATE FUNCTION dbo.g (@a int) RETURNS int WITH CALLED ON NULL INPUT AS BEGIN RETURN 7 END").unwrap();
    assert_eq!(text(&mut s, "SELECT dbo.f(NULL, 1), dbo.f(1, NULL), dbo.f(1, DEFAULT), dbo.g(NULL)"), "NULL NULL 7 7");
    assert_eq!(text(&mut s, "SELECT dbo.f(x, 1) FROM (VALUES (1), (NULL)) v (x) ORDER BY x"), "NULL;7");
    assert_eq!(text(&mut s, "DECLARE @r int, @n int; EXEC @r = dbo.f @n, 1; SELECT @r; SET @r = dbo.f(@n, 1); SELECT @r"), "7;NULL");
    assert_eq!(text(&mut s, "SELECT CAST(null_on_null_input AS int) FROM sys.sql_modules ORDER BY object_id"), "1;0");
}

#[test]
fn a_used_type_stays() {
    let mut s = session();
    s.execute_batch("CREATE TYPE dbo.tt AS TABLE (a int); CREATE TYPE dbo.al FROM varchar(9)").unwrap();
    for (create, drop, ty) in [
        ("CREATE PROC p1 @t dbo.tt READONLY AS SELECT 1", "DROP PROC p1", "tt"), ("CREATE PROC p2 @a al AS SELECT 1", "DROP PROC p2", "al"),
        ("CREATE FUNCTION f1 (@a int) RETURNS dbo.al AS BEGIN RETURN 1 END", "DROP FUNCTION f1", "al"),
    ] {
        s.execute_batch(create).unwrap();
        assert_eq!(errors(&mut s, &format!("DROP TYPE dbo.{ty}")), [3732], "{create}");
        s.execute_batch(drop).unwrap();
    }
    s.execute_batch("CREATE PROC p3 AS DECLARE @t dbo.tt; SELECT 1").unwrap();
    text(&mut s, "DROP TYPE dbo.tt; DROP TYPE dbo.al");
}

#[test]
fn a_sequence_shows_its_type() {
    let mut s = session();
    s.execute_batch("CREATE SEQUENCE q1 AS decimal(12, 0) START WITH 3 INCREMENT BY 2; CREATE SEQUENCE q2 AS smallint").unwrap();
    assert_eq!(text(&mut s, "SELECT NEXT VALUE FOR q1"), "3");
    assert_eq!(text(&mut s, "SELECT CAST(current_value AS int), CAST(increment AS int), CAST(last_used_value AS int),
        CAST(SQL_VARIANT_PROPERTY(start_value, 'BaseType') AS varchar(20)) FROM sys.sequences ORDER BY name"),
        "3 2 3 decimal;-32768 1 NULL smallint");
}
