//! The column types of joined queries, measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlType};

#[test]
fn a_join_keeps_the_types_of_computed_columns() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    for sql in ["CREATE TABLE dbo.m(id int NOT NULL PRIMARY KEY)",
        "CREATE TABLE dbo.x(id int NOT NULL PRIMARY KEY, mid int, i int, b bigint, v varchar(10), n nvarchar(10))",
        "INSERT dbo.m VALUES (1), (2)", "INSERT dbo.x VALUES (1, 1, NULL, 5000000000, 'ab', N'cd')"]
    {
        s.execute_batch(sql).unwrap();
    }
    for (e, ty, nullable) in [
        ("COALESCE(x.i, x.b)", SqlType::BigInt, true),
        ("IIF(x.id = 1, x.b, x.i)", SqlType::BigInt, true),
        ("COALESCE(x.v, x.n)", SqlType::NVarChar(Some(10)), true),
        ("UPPER(x.v)", SqlType::VarChar(Some(10)), true),
        ("NULLIF(x.i, 1)", SqlType::Int, true),
        ("ISNULL(x.i, 0)", SqlType::Int, false),
        ("'abc'", SqlType::VarChar(Some(3)), false),
        ("CASE WHEN x.i = 1 THEN 'a' ELSE 'bcd' END", SqlType::VarChar(Some(3)), false),
    ] {
        for join in ["JOIN", "LEFT JOIN"] {
            let sql = format!("SELECT m.id, {e} AS r FROM dbo.m m {join} dbo.x x ON x.mid = m.id ORDER BY m.id");
            let out = s.execute_batch(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!("{sql}") };
            assert_eq!((&set.columns[1].sql_type, set.columns[1].nullable), (&ty, nullable), "{sql}");
        }
    }
    let out = s.execute_batch("SELECT COALESCE(x.i, x.b) FROM dbo.m m JOIN dbo.x x ON x.mid = m.id").unwrap();
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!() };
    assert_eq!(set.rows[0][0].as_i64().unwrap(), Some(5_000_000_000));
}

fn ids(s: &mut pockettsql_engine::Session, sql: &str) -> Vec<Vec<Option<i64>>> {
    let out = s.execute_batch(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!("{sql}") };
    set.rows.iter().map(|r| r.iter().map(|v| v.as_i64().unwrap()).collect()).collect()
}

#[test]
fn an_outer_join_keeps_rows_that_a_condition_gives_a_value() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.m(id int NOT NULL PRIMARY KEY); CREATE TABLE dbo.x(id int NOT NULL PRIMARY KEY, mid int, v varchar(10));
        INSERT dbo.m VALUES (1), (2); INSERT dbo.x VALUES (1, 1, 'a')").unwrap();
    for condition in ["ISNULL(x.v, '') = ''", "COALESCE(x.v, '') = ''", "ISNULL(x.v, '') <> 'a'", "ISNULL(x.v, 'q') LIKE 'q%'",
        "ISNULL(x.v, 'q') IN ('q', 'r')", "ISNULL(x.v, 'q') BETWEEN 'p' AND 'r'", "CASE WHEN x.v = 'a' THEN 'n' ELSE 'y' END = 'y'",
        "CONCAT(x.v, 'z') = 'z'"]
    {
        let on = "x.mid = m.id";
        assert_eq!(ids(&mut s, &format!("SELECT m.id, x.id FROM dbo.m m LEFT JOIN dbo.x x ON {on} WHERE {condition}")), [[Some(2), None]], "{condition}");
        assert_eq!(ids(&mut s, &format!("SELECT m.id, x.id FROM dbo.x x RIGHT JOIN dbo.m m ON {on} WHERE {condition}")), [[Some(2), None]], "{condition}");
        assert_eq!(ids(&mut s, &format!("SELECT m.id, x.id FROM dbo.x x FULL JOIN dbo.m m ON {on} WHERE {condition}")), [[Some(2), None]], "{condition}");
    }
}

#[test]
fn varchar_and_nvarchar_keys_join() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.a(id int NOT NULL PRIMARY KEY, v varchar(10), c char(5));
        CREATE TABLE dbo.b(id int NOT NULL PRIMARY KEY, n nvarchar(10));
        INSERT dbo.a VALUES (1, 'Abc', 'x'), (2, 'q', 'y'); INSERT dbo.b VALUES (5, N'abc'), (6, N'X')").unwrap();
    for (sql, expected) in [
        ("SELECT a.id, b.id FROM dbo.a a JOIN dbo.b b ON a.v = b.n", vec![vec![Some(1), Some(5)]]),
        ("SELECT a.id, b.id FROM dbo.a a JOIN dbo.b b ON b.n = a.c", vec![vec![Some(1), Some(6)]]),
        ("SELECT a.id, b.id FROM dbo.a a JOIN dbo.b b ON UPPER(a.v) = b.n", vec![vec![Some(1), Some(5)]]),
        ("SELECT id FROM dbo.a WHERE v IN (SELECT n FROM dbo.b)", vec![vec![Some(1)]]),
        ("SELECT id FROM dbo.a a WHERE NOT EXISTS (SELECT 1 FROM dbo.b b WHERE b.n = a.v)", vec![vec![Some(2)]]),
    ] {
        assert_eq!(ids(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn text_takes_the_type_of_the_number_it_is_compared_with() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.t(id int NOT NULL PRIMARY KEY, d decimal(9,2), m money, v varchar(10), n nvarchar(10));
        INSERT dbo.t VALUES (1, 1.24, 1.2394, '1.239', N'1.2394'), (2, 1000, 1000, '1,000', N'$1000')").unwrap();
    for condition in ["id = 1 AND d = v", "id = 1 AND d = n", "id = 1 AND m = n", "id = 1 AND NOT (d IS DISTINCT FROM v)"] {
        assert_eq!(ids(&mut s, &format!("SELECT id FROM dbo.t WHERE {condition}")), [[Some(1)]], "{condition}");
    }
    assert_eq!(ids(&mut s, "SELECT id FROM dbo.t WHERE id = 2 AND m = v AND m = n"), [[Some(2)]]);
    for (condition, number) in [("d = v", 8114), ("d > n", 8114), ("d < 'x'", 8114), ("m < 'x'", 235)] {
        let error = s.execute_batch(&format!("SELECT id FROM dbo.t WHERE id = 2 AND {condition}")).unwrap_err();
        assert_eq!(error.number, number, "{condition}");
    }
}

#[test]
fn outer_joins_apply_every_condition() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.a(id int NOT NULL PRIMARY KEY, k int NULL, n int NOT NULL);
        INSERT dbo.a VALUES (1, 1, 2), (2, 1, 2), (3, NULL, 3)").unwrap();
    // The two tables of the last equality are joined before z.
    assert_eq!(ids(&mut s, "SELECT x.id, y.id, z.id FROM dbo.a x CROSS JOIN dbo.a y LEFT JOIN dbo.a z ON z.id = x.k AND y.id = x.n
        WHERE x.id = 1 ORDER BY y.id"),
        [[Some(1), Some(1), None], [Some(1), Some(2), Some(1)], [Some(1), Some(3), None]]);
    assert_eq!(ids(&mut s, "SELECT x.id, y.id, z.id FROM dbo.a x FULL JOIN dbo.a y ON y.id = x.id JOIN dbo.a z ON z.id = 3 AND y.n = x.id ORDER BY x.id"),
        [[Some(2), Some(2), Some(3)], [Some(3), Some(3), Some(3)]]);
    // NULL NOT IN (…) is unknown, also for a NOT NULL column.
    assert_eq!(ids(&mut s, "SELECT x.id, y.id FROM dbo.a x LEFT JOIN dbo.a y ON y.id = x.k AND x.id = 1 WHERE y.n NOT IN (SELECT id FROM dbo.a WHERE id = 1)"),
        [[Some(1), Some(1)]]);
    assert_eq!(ids(&mut s, "SELECT x.id, y.n FROM dbo.a x JOIN dbo.a y ON y.id = x.id AND y.k = x.k ORDER BY x.id"),
        [[Some(1), Some(2)], [Some(2), Some(2)]]);
    // The join adds no row, but the aggregate reads its column.
    assert_eq!(ids(&mut s, "SELECT x.id, COUNT(y.id), SUM(y.n) FROM dbo.a x LEFT JOIN dbo.a y ON y.id = x.k GROUP BY x.id ORDER BY x.id"),
        [[Some(1), Some(1), Some(2)], [Some(2), Some(1), Some(2)], [Some(3), Some(0), None]]);
}

#[test]
fn two_columns_of_one_expression_can_both_sort() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.a(id int NOT NULL, k int NULL); INSERT dbo.a VALUES (2, 2), (1, 1)").unwrap();
    for order in ["g, h", "1, 2", "1, h", "h, k", "k, h", "a.k, 2", "2, a.k"] {
        assert_eq!(ids(&mut s, &format!("SELECT k AS g, k AS h FROM dbo.a ORDER BY {order}")), [[Some(1), Some(1)], [Some(2), Some(2)]]);
    }
    for order in ["g, g", "1, 1", "1, g", "g, k", "k, k", "k, a.k", "a.k, 1", "h, 2"] {
        assert_eq!(s.execute_batch(&format!("SELECT k AS g, k AS h FROM dbo.a ORDER BY {order}")).unwrap_err().number, 169, "{order}");
    }
    // TypeORM pages its rows like this.
    let paged = |order: &str| format!("SELECT DISTINCT d.r AS ids, d.r FROM (SELECT k AS r FROM dbo.a) d ORDER BY {order} OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY");
    assert_eq!(ids(&mut s, &paged("d.r DESC, r ASC")), [[Some(2), Some(2)], [Some(1), Some(1)]]);
    assert_eq!(s.execute_batch(&paged("d.r DESC, ids ASC")).unwrap_err().number, 169);
    assert_eq!(s.execute_batch("SELECT id FROM dbo.a ORDER BY k, a.k").unwrap_err().number, 169);
    let out = s.execute_batch("SELECT k FROM dbo.a INTERSECT SELECT id FROM dbo.a").unwrap();
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!() };
    assert!(!set.columns[0].nullable);
}
