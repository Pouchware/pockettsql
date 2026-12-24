//! Rules that recorded answers of SQL Server 2022 showed.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

/// The rows and errors of a batch.
fn run(s: &mut Session, sql: &str) -> String {
    let out = match s.execute_batch(sql) {
        Ok(out) => out,
        Err(e) => return format!("E{}.{}", e.number, e.state),
    };
    out.into_iter().flat_map(|o| match o {
        ExecOutput::ResultSet(r) => r.rows.iter().map(|row| {
            row.iter().map(|v| if v.is_null() { "NULL".into() } else { v.to_display_string() }).collect::<Vec<_>>().join(" ")
        }).collect(),
        ExecOutput::Error(e) => vec![format!("E{}.{}", e.number, e.state)],
        _ => Vec::new(),
    }).collect::<Vec<_>>().join(";")
}

#[test]
fn a_view_in_parentheses_needs_column_names() {
    let mut s = session();
    assert_eq!(run(&mut s, "CREATE VIEW v1 AS (SELECT DATEADD(month, 1, '2021-01-01'))"), "E4511.1");
    assert_eq!(run(&mut s, "CREATE VIEW v2 AS ((SELECT 1 AS a))"), "");
    assert_eq!(run(&mut s, "SELECT a FROM v2"), "1");
}

#[test]
fn a_conversion_takes_only_system_types() {
    let mut s = session();
    run(&mut s, "CREATE TYPE ty FROM int");
    assert_eq!(run(&mut s, "SELECT CAST(1 AS ty)"), "E243.2");
    assert_eq!(run(&mut s, "SELECT CAST(1 AS float8)"), "E243.1");
}

#[test]
fn savepoints_with_the_same_name_end_one_by_one() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int)");
    for written in [false, true] {
        run(&mut s, "BEGIN TRAN; INSERT t VALUES (1); SAVE TRAN sp1; INSERT t VALUES (2); SAVE TRAN sp2; INSERT t VALUES (3); SAVE TRAN SP2; INSERT t VALUES (4)");
        if written {
            assert_eq!(run(&mut s, "SELECT COUNT(*) FROM t"), "4");
        }
        assert_eq!(run(&mut s, "ROLLBACK TRAN sp2; SELECT COUNT(*) FROM t"), "3");
        assert_eq!(run(&mut s, "ROLLBACK TRAN sp2; SELECT COUNT(*) FROM t"), "2");
        assert_eq!(run(&mut s, "ROLLBACK TRAN sp1; SELECT COUNT(*) FROM t; ROLLBACK"), "1");
    }
}

#[test]
fn a_trigger_can_roll_back_to_a_savepoint_of_an_outer_trigger() {
    let mut s = session();
    for sql in [
        "CREATE TABLE t1 (a int); CREATE TABLE t2 (a int); CREATE TABLE t3 (a int); INSERT t2 VALUES (1); INSERT t3 VALUES (1)",
        "CREATE TRIGGER r1 ON t1 INSTEAD OF INSERT AS BEGIN TRAN; UPDATE t2 SET a = 2; COMMIT; SELECT a FROM inserted",
        "CREATE TRIGGER r2 ON t2 INSTEAD OF UPDATE AS SAVE TRAN sp1; SAVE TRAN sp2; DELETE t3; ROLLBACK TRAN sp1",
        "CREATE TRIGGER r3 ON t3 INSTEAD OF DELETE AS INSERT t3 VALUES (1); ROLLBACK TRAN sp2",
    ] {
        assert_eq!(run(&mut s, sql), "", "{sql}");
    }
    assert_eq!(run(&mut s, "INSERT t1 VALUES (2)"), "2");
    assert_eq!(run(&mut s, "BEGIN TRAN; INSERT t1 VALUES (3); SELECT @@TRANCOUNT; COMMIT; SELECT COUNT(*) FROM t3"), "3;1;1");
}

#[test]
fn a_constraint_of_the_table_can_follow_a_column_without_a_comma() {
    let mut s = session();
    assert_eq!(run(&mut s, "CREATE TABLE t (a int UNIQUE (a DESC), b varchar(30) UNIQUE (b ASC), c int NOT NULL PRIMARY KEY (c))"), "");
    assert_eq!(run(&mut s, "SELECT COUNT(*) FROM sys.indexes WHERE object_id = OBJECT_ID('t')"), "3");
}

#[test]
fn date_parts_become_integers() {
    let mut s = session();
    assert_eq!(run(&mut s, "DECLARE @a decimal(5, 2) = 12.34; SELECT DATEFROMPARTS(2024, @a, 1)"), "2024-12-01");
    assert_eq!(run(&mut s, "DECLARE @a decimal(5, 2) = -999.99; SELECT DATEFROMPARTS(2024, @a, 1)"), "E289.1");
    assert_eq!(run(&mut s, "DECLARE @a char(5) = 'ab'; SELECT DATEFROMPARTS(2024, @a, 1)"), "E245.1");
    assert_eq!(run(&mut s, "DECLARE @a char(5) = 'ab'; SELECT OBJECT_NAME(@a)"), "E245.1");
    assert_eq!(run(&mut s, "DECLARE @a date = '2024-02-29'; SELECT OBJECT_NAME(@a)"), "E206.2");
}

#[test]
fn a_function_can_return_an_alias_type() {
    let mut s = session();
    run(&mut s, "CREATE TYPE phone FROM nvarchar(20) NOT NULL");
    run(&mut s, "CREATE FUNCTION f (@p phone) RETURNS phone AS BEGIN RETURN @p END");
    assert_eq!(run(&mut s, "DECLARE @p phone = N'123'; SELECT dbo.f(@p)"), "123");
    run(&mut s, "CREATE FUNCTION g (@p phone) RETURNS TABLE AS RETURN (SELECT @p AS a)");
    assert_eq!(run(&mut s, "SELECT a FROM g(N'45')"), "45");
    run(&mut s, "CREATE FUNCTION h (@p phone) RETURNS phone AS BEGIN DECLARE @q phone = @p; SET @q = @q + N'0'; RETURN @q END");
    assert_eq!(run(&mut s, "SELECT dbo.h(N'6')"), "60");
}
