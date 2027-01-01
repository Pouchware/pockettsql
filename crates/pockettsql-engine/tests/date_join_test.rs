//! Joins on dates find their rows with an index and keep their results.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    for sql in [
        "CREATE TABLE dbo.days(id int NOT NULL PRIMARY KEY, d date NULL, kind varchar(10) NOT NULL)",
        "CREATE INDEX ix_days ON dbo.days(d)",
        "WITH n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 799)
         INSERT dbo.days SELECT i + 1, DATEADD(day, i, '2024-01-01'), IIF(i % 7 = 4, 'odd', 'even') FROM n OPTION (MAXRECURSION 0)",
        "INSERT dbo.days VALUES (9001, NULL, 'none')",
        "CREATE TABLE dbo.spans(id int NOT NULL PRIMARY KEY, a datetime NULL, b datetime2(7) NULL, s smalldatetime NULL)",
        "INSERT dbo.spans VALUES (1, '2024-02-28 00:00:00', '2024-03-01 00:00:00', '2024-02-29 00:00:00'),
            (2, '2024-02-28 00:00:00.003', '2024-03-01 23:59:59.9999999', '2024-02-29 12:30:00'),
            (3, '2023-12-31 23:59:59.997', '2024-01-01', '2024-01-01'), (4, NULL, '2024-05-01', NULL),
            (5, '2024-06-01', NULL, '2024-06-01'), (6, '2025-01-01', '2024-01-01', '2024-07-04')",
    ] {
        s.execute_batch(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    s
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Option<i64>>> {
    let out = s.execute_batch(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!("{sql}") };
    set.rows.iter().map(|r| r.iter().map(|v| v.as_i64().unwrap()).collect()).collect()
}

fn plan(s: &mut Session, sql: &str) -> String {
    s.execute_batch("SET SHOWPLAN_TEXT ON").unwrap();
    let out = s.execute_batch(sql).unwrap();
    s.execute_batch("SET SHOWPLAN_TEXT OFF").unwrap();
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!("{sql}") };
    set.rows[1..].iter().map(|r| r[0].to_display_string()).collect::<Vec<_>>().join("\n")
}

/// The conversion in the second form hides the column, so it gives the plain comparison.
#[test]
fn a_date_column_meets_timestamps() {
    let mut s = session();
    for condition in ["{d} BETWEEN p.a AND p.b", "{d} NOT BETWEEN p.a AND p.b", "NOT ({d} BETWEEN p.a AND p.b)", "{d} = p.a", "{d} <> p.a",
        "{d} < p.a", "{d} <= p.a", "{d} > p.a", "{d} >= p.a", "p.b < {d}", "p.b <= {d}", "p.b > {d}", "p.b >= {d}", "p.s = {d}",
        "NOT ({d} >= p.a)", "NOT (p.b > {d})", "({d} = p.s OR {d} < p.a)", "CASE WHEN {d} <= p.s THEN 1 ELSE 0 END = 0"]
    {
        let sql = |d: &str| format!("SELECT p.id, c.id FROM dbo.spans p JOIN dbo.days c ON {} ORDER BY p.id, c.id", condition.replace("{d}", d));
        let expected = rows(&mut s, &sql("CAST(CAST(c.d AS varchar(30)) AS datetime2(7))"));
        assert_eq!(rows(&mut s, &sql("c.d")), expected, "{condition}");
    }
    let sql = "SELECT c.id FROM dbo.spans p LEFT JOIN dbo.days c ON c.d BETWEEN p.a AND p.b";
    assert_eq!(rows(&mut s, sql).len(), 9);
    assert!(plan(&mut s, sql).contains("(d>? AND d<?)"), "{}", plan(&mut s, sql));
}

/// With statistics SQLite computes a constant bound while it plans, and hands
/// the integer arguments of the conversion over as text.
#[test]
fn statistics_do_not_break_constant_bounds() {
    let mut s = session();
    let queries = ["SELECT COUNT(*) FROM dbo.days WHERE d >= '2024-02-01'",
        "SELECT COUNT(*) FROM dbo.days WHERE d < DATEADD(day, 31, '2024-01-01')", "SELECT COUNT(*) FROM dbo.days WHERE d = DATEFROMPARTS(2024, 2, 1)",
        "SELECT COUNT(*) FROM dbo.spans p JOIN dbo.days c ON c.d BETWEEN p.a AND p.b WHERE c.d >= '2024-02-29'"];
    let before = queries.map(|sql| rows(&mut s, sql));
    assert_eq!(before[..3], [[[Some(769)]], [[Some(31)]], [[Some(1)]]]);
    s.execute_batch("EXEC sp_updatestats").unwrap();
    assert_eq!(queries.map(|sql| rows(&mut s, sql)), before);
}

#[test]
fn a_join_on_the_parts_of_a_date_searches() {
    let mut s = session();
    for join in ["JOIN", "LEFT JOIN"] {
        for condition in ["{day} AND {month}", "c.d >= p.a AND ({day} AND {month})", "{day} OR {month}", "NOT ({day}) AND c.id < 40",
            "{day} AND c.kind = 'odd'"]
        {
            let sql = |day: &str, month: &str| format!("SELECT p.id, c.id, DAY(c.d), ROW_NUMBER() OVER (ORDER BY p.id, c.id) FROM dbo.spans p {join} dbo.days c ON {} ORDER BY p.id, c.id",
                condition.replace("{day}", day).replace("{month}", month));
            // An addition is not a part of a date, so nothing is stored for it.
            let expected = rows(&mut s, &sql("DAY(c.d) + 0 = DAY(p.a)", "MONTH(c.d) + 0 = MONTH(p.a)"));
            assert_eq!(rows(&mut s, &sql("DAY(c.d) = DAY(p.a)", "MONTH(p.a) = MONTH(c.d)")), expected, "{join} {condition}");
        }
    }
    let sql = "SELECT c.*, ROW_NUMBER() OVER (ORDER BY c.id) AS n FROM dbo.spans p JOIN dbo.days c ON DAY(c.d) = DAY(p.a) AND MONTH(c.d) = MONTH(p.a)";
    let shown = plan(&mut s, sql);
    assert!(shown.contains("AUTOMATIC") && shown.contains("__key0=? AND __key1=?"), "{shown}");
    let out = s.execute_batch(sql).unwrap();
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!() };
    assert_eq!(set.columns.len(), 4);
    // An ordinary key keeps its own index.
    assert!(!plan(&mut s, "SELECT ROW_NUMBER() OVER (ORDER BY c.id) FROM dbo.spans p JOIN dbo.days c ON c.id = p.id AND DAY(c.d) = DAY(p.a)").contains("__key"));
}

/// The stored parts of a date must not take the name of a column.
#[test]
fn date_parts_do_not_hide_columns() {
    let mut s = session();
    for name in ["__key0", "__KEY0", "__key0_", "__key1"] {
        s.execute_batch(&format!("CREATE TABLE dbo.keyed(id int PRIMARY KEY, d date, {name} int); INSERT dbo.keyed VALUES (10, '2024-02-15', 999), (11, '2024-02-16', 15)")).unwrap();
        s.execute_batch("CREATE TABLE dbo.single(id int PRIMARY KEY, d date); INSERT dbo.single VALUES (1, '2024-01-15')").unwrap();
        for part in ["DAY(b.d) = DAY(a.d)", "DAY(b.d) = DAY(a.d) AND YEAR(b.d) = YEAR(a.d)"] {
            let sql = format!("SELECT b.{name}, ROW_NUMBER() OVER (ORDER BY b.id) FROM dbo.single a JOIN dbo.keyed b ON {part}");
            assert_eq!(rows(&mut s, &sql), [[Some(999), Some(1)]], "{sql}");
        }
        s.execute_batch("DROP TABLE dbo.keyed; DROP TABLE dbo.single").unwrap();
    }
}

/// An index may not make a comparison compute a random value more than once.
#[test]
fn a_comparison_computes_its_operand_once() {
    let mut s = session();
    for sql in [
        "CREATE TABLE dbo.zeros(id int NOT NULL PRIMARY KEY, n decimal(18,0) NOT NULL, d date NOT NULL)",
        "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000) INSERT dbo.zeros SELECT i, 0, '2024-01-01' FROM n OPTION (MAXRECURSION 0)",
        "CREATE INDEX ix_n ON dbo.zeros(n)",
        "CREATE INDEX ix_d ON dbo.zeros(d)",
        "CREATE FUNCTION dbo.same(@n int) RETURNS int AS BEGIN DECLARE @r int = @n; RETURN @r END",
    ] {
        s.execute_batch(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let coin = "ABS(CHECKSUM(NEWID())) % 2";
    let random = [
        format!("n = CAST({coin} AS int)"),
        format!("CAST({coin} AS int) = n"),
        format!("n >= CAST({coin} AS decimal(9,0))"),
        "n = CAST(CRYPT_GEN_RANDOM(1) AS int) % 2".to_owned(),
        format!("d = DATEADD(day, {coin}, CAST('2024-01-01' AS datetime))"),
        format!("d >= DATEADD(day, {coin}, CAST('2024-01-01' AS datetime2))"),
        format!("d < DATEADD(hour, 24 * ({coin}), CAST('2024-01-01' AS datetime))"),
        format!("NOT (d < DATEADD(day, {coin}, CAST('2024-01-01' AS datetime)))"),
    ];
    for condition in random {
        // About half of the rows, with more than nine standard deviations to each side.
        let sql = format!("SELECT COUNT(*) FROM dbo.zeros WHERE {condition}");
        let count = rows(&mut s, &sql)[0][0].unwrap();
        assert!((790..=1210).contains(&count), "{condition}: {count}");
    }
    for condition in ["n = (SELECT MIN(n) FROM dbo.zeros)", "n = dbo.same(0)", "d >= (SELECT MIN(CAST(d AS datetime)) FROM dbo.zeros)"] {
        assert_eq!(rows(&mut s, &format!("SELECT COUNT(*) FROM dbo.zeros WHERE {condition}")), [[Some(2000)]], "{condition}");
    }
    assert!(plan(&mut s, "SELECT id FROM dbo.zeros WHERE n = 5").contains("ix_n"));
}
