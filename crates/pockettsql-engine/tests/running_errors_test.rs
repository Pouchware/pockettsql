//! Errors of running statements, GENERATE_SERIES and the IDENTITY function of
//! SELECT INTO, as measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, ResultSet, SqlType};

fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.w(id int PRIMARY KEY, c int NULL, s varchar(9) NULL);
        INSERT dbo.w VALUES (1,10,'a'),(2,20,'b'),(5,50,'c');").unwrap();
    s
}

fn last(s: &mut Session, sql: &str) -> ResultSet {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    out.into_iter().rev().find_map(|o| match o {
        ExecOutput::ResultSet(set) => Some(set),
        _ => None,
    }).unwrap()
}

fn rows(s: &mut Session, sql: &str) -> String {
    last(s, sql).rows.iter().map(|r| r.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>().join("|")
}

#[test]
fn an_error_of_a_row_ends_only_the_statement() {
    let mut s = session();
    for (value, number) in [
        ("LEN(LEFT('abc', -id))", 537), ("LEN(RIGHT('abc', -id))", 536),
        ("LEN(TRANSLATE('abc', 'ab', REPLICATE('c', id + 5)))", 9828),
        ("YEAR(SWITCHOFFSET(SYSDATETIMEOFFSET(), 900 * id))", 9812),
        ("(SELECT COUNT(*) FROM STRING_SPLIT('a,b', LEFT('zz', id + 1)))", 214),
        ("(SELECT id FROM dbo.w)", 512),
    ] {
        assert_eq!(rows(&mut s, &format!("UPDATE dbo.w SET c = {value}; SELECT @@ERROR")), number.to_string(), "{value}");
    }
    assert_eq!(s.execute_batch("SELECT LEFT('abc', -1); SELECT 1").unwrap_err().number, 536);
}

#[test]
fn some_caught_errors_doom_the_transaction() {
    let mut s = session();
    for (statement, expected) in [
        ("MERGE dbo.w t USING (VALUES (2),(2)) v(i) ON t.id = v.i WHEN MATCHED THEN UPDATE SET c = 1", "8672 -1"),
        ("UPDATE dbo.w SET c = JSON_VALUE('{\"a\":1}', 'strict $.b' + LEFT(s, 0))", "13608 -1"),
        ("UPDATE dbo.w SET s = JSON_MODIFY('{\"a\":1}', 'append strict $.a', 2)", "13621 -1"),
        ("UPDATE dbo.w SET s = STRING_ESCAPE('a', 'bad' + s)", "13622 -1"),
        ("UPDATE dbo.w SET c = LEN(LEFT('abc', -id))", "537 1"),
    ] {
        let sql = format!("BEGIN TRAN; BEGIN TRY {statement}; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE(); END CATCH; ROLLBACK");
        assert_eq!(rows(&mut s, &sql), expected, "{statement}");
    }
}

#[test]
fn a_failed_select_into_leaves_the_empty_table() {
    let mut s = session();
    assert_eq!(rows(&mut s, "SELECT id, 1 / (id - 1) AS x INTO dbo.f1 FROM dbo.w; SELECT COUNT(*) FROM dbo.f1"), "0");
    assert_eq!(rows(&mut s, "SELECT id, 1 / (id - 1) AS x INTO #f2 FROM dbo.w; SELECT COUNT(*) FROM #f2"), "0");
    s.execute_batch("BEGIN TRAN; SELECT id, 1 / (id - 1) AS x INTO dbo.f3 FROM dbo.w; ROLLBACK; SELECT 1").unwrap();
    assert_eq!(s.execute_batch("SELECT * FROM dbo.f3").unwrap_err().number, 208);
    assert_eq!(s.execute_batch("SELECT id, id + 1 INTO #f4 FROM dbo.w").unwrap_err().number, 1038);
}

#[test]
fn series_have_the_type_of_their_arguments() {
    let mut s = session();
    assert_eq!(rows(&mut s, "SELECT value FROM GENERATE_SERIES(1.0, 2.0, 0.25)"), "1.00|1.25|1.50|1.75|2.00");
    assert_eq!(rows(&mut s, "SELECT value FROM GENERATE_SERIES(5, 1, -2)"), "5|3|1");
    assert_eq!(rows(&mut s, "SELECT value FROM GENERATE_SERIES(3, 1)"), "3|2|1");
    assert_eq!(rows(&mut s, "SELECT value FROM GENERATE_SERIES(2147483646, 2147483647)"), "2147483646|2147483647");
    let set = last(&mut s, "DECLARE @a tinyint = 254, @b tinyint = 255; SELECT value FROM GENERATE_SERIES(@a, @b)");
    assert_eq!((set.rows.len(), &set.columns[0].sql_type), (2, &SqlType::TinyInt));
    assert_eq!(rows(&mut s, "SELECT w.id, g.value FROM dbo.w w CROSS APPLY GENERATE_SERIES(1, w.id) g WHERE w.id < 3"), "1 1|2 1|2 2");
    assert_eq!(rows(&mut s, "SELECT w.id, g.value FROM dbo.w w OUTER APPLY GENERATE_SERIES(1, NULLIF(w.id, 1)) g WHERE w.id < 3"),
        "1 NULL|2 1|2 2");
    for (call, number) in [("1, 3, 0", 4199), ("1, 3, 1 - 1", 4199), ("1, 3.5", 5373), ("'1', '3'", 8116), ("1e0, 3e0", 8116), ("1", 313), ("1, 2, 3, 4", 8144)] {
        assert_eq!(s.execute_batch(&format!("SELECT * FROM GENERATE_SERIES({call})")).unwrap_err().number, number, "{call}");
    }
    assert_eq!(s.execute_batch("DECLARE @i int = 0; SELECT * FROM GENERATE_SERIES(1, 3, @i)").unwrap_err().number, 4199);
}

#[test]
fn select_into_numbers_rows() {
    let mut s = session();
    assert_eq!(rows(&mut s, "SELECT IDENTITY(int, 1, 1) AS n, s INTO dbo.i1 FROM dbo.w; INSERT dbo.i1(s) VALUES ('z'); SELECT * FROM dbo.i1"),
        "1 a|2 b|3 c|4 z");
    assert_eq!(rows(&mut s, "SELECT SCOPE_IDENTITY()"), "4");
    assert_eq!(rows(&mut s, "SELECT TOP 2 n = IDENTITY(bigint, 100, -5), w.s INTO #i2 FROM dbo.w w ORDER BY id DESC; SELECT * FROM #i2 ORDER BY n DESC"),
        "100 c|95 b");
    assert_eq!(rows(&mut s, "SELECT IDENTITY(int) AS n, w.* INTO #i3 FROM dbo.w w; SELECT n, id FROM #i3"), "1 1|2 2|3 5");
    for (sql, number) in [
        ("SELECT IDENTITY(int, 1, 1) AS n FROM dbo.w", 177),
        ("SELECT IDENTITY(int, 1, 1) AS a, IDENTITY(int, 1, 1) AS b INTO #e FROM dbo.w", 8109),
        ("SELECT IDENTITY(int, 1, 0) AS a INTO #e FROM dbo.w", 2753),
        ("SELECT IDENTITY(varchar(9), 1, 1) AS a INTO #e FROM dbo.w", 2749),
        ("SELECT IDENTITY(int, 1, 1) AS n, k INTO #e FROM (SELECT 1 AS k) x UNION ALL SELECT 5, 6", 1057),
        ("SELECT IDENTITY(int, 1, 1) AS m, n INTO #e FROM dbo.i1", 8108),
    ] {
        assert_eq!(s.execute_batch(sql).unwrap_err().number, number, "{sql}");
    }
}

#[test]
fn a_list_of_values_cannot_be_empty() {
    let mut s = session();
    for sql in ["SELECT id FROM dbo.w WHERE id IN ()", "SELECT id FROM dbo.w WHERE id NOT IN ()", "SELECT id FROM dbo.w WHERE id IN (1, )"] {
        let error = s.execute_batch(sql).unwrap_err();
        assert_eq!((error.number, error.message.as_str()), (102, "Incorrect syntax near ')'."), "{sql}");
    }
    assert_eq!(rows(&mut s, "SELECT id FROM dbo.w WHERE id IN (1, 5) ORDER BY id"), "1|5");
}
