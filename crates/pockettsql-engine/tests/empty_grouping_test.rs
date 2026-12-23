//! Grouping sets over no rows, BETWEEN with an unknown bound, and columns that
//! cannot be NULL, as measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, ResultSet};

fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.p(id int PRIMARY KEY, i int NULL, d decimal(9,2) NULL, f float NOT NULL, n int NOT NULL);
        INSERT dbo.p VALUES (1,5,1.5,1,1),(2,5,NULL,1,1),(3,1,NULL,1,1);
        CREATE TABLE dbo.q(k int PRIMARY KEY, g int NULL); INSERT dbo.q VALUES (1,NULL),(2,9),(3,0);").unwrap();
    s
}

fn result(s: &mut Session, sql: &str) -> ResultSet {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    out.into_iter().rev().find_map(|o| match o {
        ExecOutput::ResultSet(set) => Some(set),
        _ => None,
    }).unwrap()
}

#[test]
fn grouping_sets_over_no_rows_return_no_row() {
    let mut s = session();
    for group in ["ROLLUP(i)", "CUBE(i, d)", "()", "GROUPING SETS((i), ())", "GROUPING SETS((), ())", "i WITH ROLLUP", "i WITH CUBE",
        "ROLLUP(i) HAVING COUNT(*) = 0"]
    {
        let sql = format!("SELECT COUNT(*) FROM dbo.p WHERE 1 = 0 GROUP BY {group}");
        assert_eq!(result(&mut s, &sql).rows.len(), 0, "{sql}");
    }
    assert_eq!(result(&mut s, "SELECT COUNT(*) FROM dbo.p WHERE 1 = 0").rows.len(), 1);
    assert_eq!(result(&mut s, "SELECT i, COUNT(*) FROM dbo.p GROUP BY ROLLUP(i)").rows.len(), 3);
}

#[test]
fn one_bound_decides_that_a_value_lies_outside() {
    let mut s = session();
    let mut ids = |sql: &str| result(&mut s, sql).rows.iter().map(|r| r[0].to_display_string()).collect::<Vec<_>>().join(" ");
    assert_eq!(ids("SELECT p.id FROM dbo.p p FULL JOIN dbo.q q ON p.id = q.k WHERE p.i NOT BETWEEN q.g AND p.d ORDER BY 1"), "1 2");
    assert_eq!(ids("SELECT p.id FROM dbo.p p FULL JOIN dbo.q q ON p.id = q.k WHERE p.i BETWEEN q.g AND p.d ORDER BY 1"), "");
}

#[test]
fn columns_know_whether_they_can_be_null() {
    let mut s = session();
    let mut nullable = |sql: &str| result(&mut s, sql).columns.iter().map(|c| c.nullable).collect::<Vec<_>>();
    assert_eq!(nullable("SELECT COALESCE(id, i), COALESCE(id, 0), COALESCE(0, i), COALESCE(i, 0), COALESCE(1.5, -1), COALESCE(1, 1.5) FROM dbo.p"),
        [true, false, false, true, false, true]);
    assert_eq!(nullable("SELECT f + f, f + n, f + d, f + 1.5, ROUND(f, 1), FLOOR(n), SIGN(n), ABS(n) FROM dbo.p"),
        [false, false, true, true, false, false, false, true]);
}

#[test]
fn a_constant_of_a_set_operation_is_as_wide_as_its_digits() {
    let mut s = session();
    for sql in ["SELECT d FROM dbo.p EXCEPT SELECT 2", "SELECT 2 EXCEPT SELECT d FROM dbo.p", "SELECT d FROM dbo.p UNION SELECT 2"] {
        assert_eq!(result(&mut s, sql).columns[0].sql_type.precision_and_scale(), (9, 2), "{sql}");
    }
    assert_eq!(result(&mut s, "SELECT d FROM dbo.p EXCEPT SELECT i FROM dbo.p").columns[0].sql_type.precision_and_scale(), (12, 2));
}
