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

/// A write that concerns a foreign key converts plain values with the first row.
#[test]
fn writes_of_foreign_keys_convert_later() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.p(id int PRIMARY KEY, u int NULL);
        CREATE TABLE dbo.f(p int REFERENCES dbo.p(id), v int NULL); INSERT dbo.p VALUES (1, 1);").unwrap();
    for (sql, number) in [
        ("UPDATE dbo.p SET id = 'x' WHERE id > 4", 0),
        ("UPDATE dbo.p SET id = 9 WHERE id > 4 AND u = 'x'", 0),
        ("UPDATE dbo.p SET id = 1/0 WHERE id > 4", 8134),
        ("UPDATE dbo.p SET u = 'x' WHERE id > 4", 245),
        ("DELETE dbo.p WHERE id > 4 AND u = 'x'", 0),
        ("UPDATE dbo.f SET p = 'x' WHERE v > 4", 0),
        ("UPDATE dbo.f SET v = 'x' WHERE v > 4", 245),
        ("DELETE dbo.f WHERE p > 4 AND v = 'x'", 245),
    ] {
        assert_eq!(error(&mut s, sql), number, "{sql}");
    }
}

#[test]
fn writes_of_unique_keys_convert_later() {
    check(&[
        ("UPDATE dbo.w SET id = id + 9, c = 'x' WHERE id > 7", 0),
        ("UPDATE dbo.w SET id = 5 WHERE id > 7 AND c = 'x'", 0),
        ("UPDATE dbo.w SET id = 'x' WHERE id > 7", 0),
        ("UPDATE dbo.w SET id = id + 9, c = 1/0 WHERE id > 7", 8134),
        ("UPDATE dbo.w SET id = id, c = 'x' WHERE id > 7", 0),
        ("UPDATE dbo.w SET c = 'x' WHERE id > 7", 245),
    ]);
}

/// An index that the write changes holds both columns.
#[test]
fn a_null_for_the_column_of_an_index_converts_later() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.p(id int PRIMARY KEY, k tinyint, amt decimal(9, 2), tag varchar(10), UNIQUE (tag, k)); INSERT dbo.p VALUES (1, 1, 10, 'a')").unwrap();
    for (sql, number) in [
        ("UPDATE dbo.p SET k = NULL, amt = 'abc' WHERE tag = ''", 0), ("UPDATE dbo.p SET k = -1, amt = 1 WHERE tag = ''", 0),
        ("UPDATE dbo.p SET k = NULL, amt = 'abc' WHERE id > 77", 8114),
        // A value to compute, such as one of a variable, makes the server compute all values first.
        ("DECLARE @d int = 1; UPDATE dbo.p SET k = -1, amt = @d WHERE tag = ''", 220),
        ("DECLARE @d int = 1; UPDATE dbo.p SET k = -1, @d = 5 WHERE tag = ''", 220),
        ("DECLARE @d int = 1; UPDATE dbo.p SET k = -1, amt = @d WHERE tag = '' AND k = 5", 0),
        // The index does not have amt.
        ("UPDATE dbo.p SET k = -1, amt = amt + 1 WHERE k > 9", 220), ("UPDATE dbo.p SET k = -1, amt = id WHERE k > 9", 0),
        ("UPDATE dbo.p SET k = -1, amt = amt + 1 WHERE tag = ''", 0),
    ] {
        assert_eq!(error(&mut s, sql), number, "{sql}");
    }
}

#[test]
fn a_bad_uniqueidentifier_has_its_own_error() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.g(i int PRIMARY KEY, g uniqueidentifier NULL)").unwrap();
    for sql in ["INSERT dbo.g VALUES (1, 'bad')", "UPDATE dbo.g SET g = 'bad' WHERE i > 7", "SELECT 1 FROM dbo.g WHERE g = 'bad'"] {
        assert_eq!(error(&mut s, sql), 8169, "{sql}");
    }
}

#[test]
fn a_write_of_one_row_computes_its_values_later() {
    check(&[
        ("UPDATE TOP (1) dbo.w SET c = 1/0 WHERE id > 7", 0),
        ("UPDATE TOP (2) dbo.w SET c = 1/0 WHERE id > 7", 8134),
        ("UPDATE TOP (1) dbo.w SET c = 1 WHERE id > 7 AND c = 1/0", 8134),
        ("INSERT TOP (1) dbo.e(q) SELECT 1/0 FROM dbo.w WHERE id > 7", 0),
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

/// A total does not compute a constant that it only has to count.
#[test]
fn count_of_a_constant_counts_the_rows() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.cc(id int PRIMARY KEY, c int NULL); INSERT dbo.cc VALUES (1, 1), (2, NULL);").unwrap();
    let mut value = |sql: &str| s.execute_batch(sql).map(|out| out.iter().find_map(|o| match o {
        pockettsql_types::ExecOutput::ResultSet(set) => set.rows.first().map(|row| row[0].to_display_string()),
        _ => None,
    }).unwrap()).map_err(|e| e.number);
    for sql in ["COUNT(1/0)", "COUNT_BIG(1.0/0)", "COUNT(ISNULL(CAST('x' AS int), 1))", "COUNT(ALL 1/0)", "COUNT(ISNULL(NULL, 1/0))",
        "COUNT(LEN('a')/0)", "COUNT(ALL id)"]
    {
        assert_eq!(value(&format!("SELECT {sql} FROM dbo.cc")).as_deref(), Ok("2"), "{sql}");
    }
    assert_eq!(value("SELECT COUNT(1/CAST(NULL AS int)) FROM dbo.cc").as_deref(), Ok("0"));
    assert_eq!(value("SELECT SUM(ALL c) FROM dbo.cc").as_deref(), Ok("1"));
    for sql in ["COUNT(DISTINCT 1/0)", "COUNT(id/0)", "COUNT(ABS(1/0))", "COUNT(1/0) OVER ()"] {
        assert_eq!(value(&format!("SELECT {sql} FROM dbo.cc")), Err(8134), "{sql}");
    }
    assert_eq!(value("SELECT COUNT(1/0) FROM dbo.cc GROUP BY c"), Err(8134));
    assert_eq!(value("SELECT COUNT(CAST('x' AS int)) FROM dbo.cc"), Err(245));
    assert_eq!(value("SELECT COUNT(1/CAST(0 AS int)) FROM dbo.cc"), Err(8134));
    assert_eq!(value("SELECT COUNT(CAST('x' AS int))").as_deref(), Ok("1"));
}

#[test]
fn an_output_list_evaluates_its_constants_first() {
    let into = "DECLARE @t table(a int); ";
    check(&[
        ("DELETE dbo.w OUTPUT 1/0 WHERE id > 7", 8134),
        ("DECLARE @z int = 0; UPDATE dbo.w SET c = 1 OUTPUT 1/@z WHERE id > 7", 8134),
        (&format!("{into}UPDATE dbo.w SET c = 1 OUTPUT 1/0 INTO @t WHERE id > 7"), 8134),
        (&format!("{into}UPDATE dbo.w SET c = 1 OUTPUT inserted.id INTO @t OUTPUT 1/0 WHERE id > 7"), 8134),
        ("DELETE w OUTPUT deleted.id + 1/0 FROM dbo.w w JOIN dbo.e e ON e.q = w.id AND w.id > 7", 8134),
        ("INSERT dbo.e(q) OUTPUT 1/0 SELECT id FROM dbo.w WHERE id > 7", 8134),
        ("INSERT dbo.e(q) OUTPUT 1/0 SELECT id FROM dbo.w WHERE id = 7", 0),
        ("DELETE dbo.w OUTPUT 1/0 WHERE id = 7", 0),
        ("DELETE dbo.w OUTPUT 1/0 WHERE 1 = 0", 0),
        ("DELETE TOP (1) dbo.w OUTPUT 1/0 WHERE id > 7", 0),
        ("DELETE dbo.w OUTPUT CASE WHEN deleted.id > 9 THEN 1/0 END WHERE id > 7", 0),
    ]);
}

#[test]
fn a_merge_with_one_action_evaluates_its_constants_first() {
    const NONE: &str = "MERGE dbo.e t USING (SELECT * FROM dbo.w WHERE id > 7) s ON t.q = s.id";
    let merge = |rest: &str| format!("{NONE} {rest};");
    for (rest, number) in [
        ("WHEN MATCHED THEN UPDATE SET q = 1/0", 8134),
        ("WHEN MATCHED THEN UPDATE SET q = 'x'", 245),
        ("WHEN NOT MATCHED THEN INSERT(q) VALUES (1/0)", 8134),
        ("WHEN MATCHED THEN DELETE OUTPUT 1/0", 8134),
        ("AND t.q = 1/0 WHEN MATCHED THEN DELETE", 8134),
        ("AND t.q = 1/0 WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT(q) VALUES (s.id)", 8134),
        ("WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT(q) VALUES (s.id) OUTPUT 1/0", 8134),
        ("WHEN MATCHED THEN UPDATE SET q = 1/0 WHEN NOT MATCHED THEN INSERT(q) VALUES (s.id)", 0),
        ("WHEN MATCHED AND s.id = 1/0 THEN DELETE", 0),
        ("AND 1 = 0 WHEN MATCHED THEN DELETE OUTPUT 1/0", 0),
        ("WHEN MATCHED THEN UPDATE SET q = CASE WHEN s.id > 9 THEN 1/0 END", 0),
    ] {
        check(&[(&merge(rest), number)]);
    }
    check(&[("MERGE dbo.w t USING (VALUES (7)) s(q) ON t.id = s.q WHEN MATCHED THEN UPDATE SET c = 1/0;", 0),
        ("MERGE TOP (1) dbo.e t USING dbo.w s ON t.q = s.id + 90 WHEN MATCHED THEN DELETE OUTPUT 1/0;", 0)]);
}
