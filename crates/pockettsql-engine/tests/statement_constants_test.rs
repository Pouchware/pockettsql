//! Constants that a statement evaluates before it reads a row, as measured on
//! SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.w(id int PRIMARY KEY, c int NULL, v varchar(5) NULL);
        INSERT dbo.w VALUES (1, 1, 'a'), (2, 2, 'b');
        CREATE TABLE dbo.e(q int NULL, r int NULL);").unwrap();
    s
}

/// The number of the first error, or 0.
fn error(s: &mut Session, sql: &str) -> i32 {
    match s.execute_batch(sql) {
        Err(e) => e.number,
        Ok(out) => out.iter().find_map(|o| match o { ExecOutput::Error(e) => Some(e.number), _ => None }).unwrap_or(0),
    }
}

fn check(cases: &[(&str, i32)]) {
    let mut s = session();
    for (sql, number) in cases {
        assert_eq!(error(&mut s, sql), *number, "{sql}");
    }
}

#[test]
fn constants_fail_without_a_row() {
    check(&[
        ("SELECT 1/0 FROM dbo.w WHERE id > 7", 8134),
        ("SELECT id FROM dbo.w WHERE id > 7 AND c = 'x'", 245),
        ("SELECT CAST('x' AS int), 1/0 FROM dbo.e", 245),
        ("SELECT CAST('x' AS int) FROM dbo.e WHERE q = 1/0", 8134),
        ("SELECT ISNULL(c, 1/0) FROM dbo.w WHERE id > 7", 8134),
        ("SELECT q FROM dbo.e ORDER BY q + 1/0", 8134),
        ("SELECT q, SUM(1/0) FROM dbo.e GROUP BY q", 8134),
        ("SELECT k FROM (SELECT q, 1/0 AS k FROM dbo.e) t", 8134),
        ("SELECT id FROM dbo.w WHERE EXISTS (SELECT 1 FROM dbo.e WHERE q = 1/0)", 8134),
        ("UPDATE dbo.w SET c = 1/0 WHERE id > 7", 8134),
        ("UPDATE dbo.w SET c = 'x' WHERE id > 7", 245),
        ("DELETE dbo.w WHERE id > 7 AND c = 1/0", 8134),
        ("INSERT dbo.e(q) SELECT 1/0 FROM dbo.e", 8134),
    ]);
}

#[test]
fn some_constants_are_not_evaluated() {
    check(&[
        ("SELECT 1/0 FROM dbo.w WHERE id = 7", 0),
        ("SELECT id FROM dbo.w WHERE id = 7 AND c = 'x'", 0),
        ("SELECT 1/0 FROM dbo.w WHERE 1 = 0", 0),
        ("SELECT 1/0 FROM dbo.w WHERE c = 1 AND c = 2", 0),
        ("SELECT TOP 0 1/0 FROM dbo.w", 0),
        ("SELECT CASE WHEN c = 9 THEN 1/0 END FROM dbo.w", 0),
        ("SELECT COALESCE(c, 1/0) FROM dbo.w", 0),
        ("SELECT q FROM (SELECT q, 1/0 AS k FROM dbo.e) t", 0),
        ("SELECT id FROM dbo.w WHERE EXISTS (SELECT 1/0 FROM dbo.e)", 0),
        ("UPDATE dbo.w SET c = 1/0 WHERE id = 7", 0),
        ("IF EXISTS (SELECT 1 FROM dbo.e WHERE r = 1/0) SELECT 1", 0),
    ]);
}

/// The server drops the replacement of a value that cannot be NULL.
#[test]
fn isnull_drops_the_replacement_of_a_known_value() {
    check(&[
        ("SELECT ISNULL(id, 1/0) FROM dbo.w", 0),
        ("SELECT ISNULL(id, 'x') FROM dbo.w WHERE id > 7", 0),
        ("SELECT ISNULL(q, 1/0) FROM dbo.e WHERE q > 7", 0),
        ("SELECT ISNULL(q, 1/0) FROM dbo.e WHERE q = 1 OR q = 2", 0),
        ("SELECT ISNULL(q, 1/0) FROM dbo.e WHERE q = 1 OR r = 2", 8134),
        ("SELECT ISNULL(e.q, 1/0) FROM dbo.e e JOIN dbo.w w ON w.id = e.q", 0),
        ("UPDATE dbo.e SET r = ISNULL(q, 1/0) WHERE q > 1", 0),
        ("SELECT ISNULL(n, 'bad') FROM (VALUES (CAST(1 AS decimal(6,2)))) t(n)", 0),
        ("DECLARE @v int = 1; SELECT ISNULL(n, 1/0) FROM (SELECT @v AS n) t", 0),
        ("SELECT 1/0 FROM (VALUES (1), (2)) t(n) WHERE n > 7", 0),
        ("SELECT 1/0 FROM dbo.e CROSS JOIN (VALUES (1)) t(n)", 8134),
    ]);
}

/// A plan that is kept must not hide the error of a later value.
#[test]
fn a_later_value_is_evaluated_again() {
    let mut s = session();
    let sql = |z: i32| format!("EXEC sp_executesql N'SELECT 1/@z FROM dbo.e', N'@z int', {z}");
    for (z, number) in [(1, 0), (1, 0), (0, 8134), (1, 0), (0, 8134)] {
        assert_eq!(error(&mut s, &sql(z)), number, "{z}");
    }
    let update = |v: &str| format!("EXEC sp_executesql N'UPDATE dbo.w SET c = @v WHERE id > 7', N'@v varchar(5)', '{v}'");
    for (v, number) in [("1", 0), ("1", 0), ("x", 245), ("1", 0)] {
        assert_eq!(error(&mut s, &update(v)), number, "{v}");
    }
}
