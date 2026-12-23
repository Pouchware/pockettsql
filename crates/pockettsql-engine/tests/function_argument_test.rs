//! The argument types of the built-in functions, measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

fn rows(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let sets = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    sets.flatten().map(|row| row.iter().map(SqlValue::to_display_string).collect::<Vec<_>>().join("|")).collect()
}

fn all(cases: &[(&str, &str)]) {
    let mut s = session();
    for (e, expected) in cases {
        assert_eq!(rows(&mut s, &format!("SELECT {e}")), [*expected], "{e}");
    }
}

fn refused(cases: &[(&str, i32)]) {
    let mut s = session();
    for (e, number) in cases {
        let error = s.execute_batch(&format!("SELECT {e}")).expect_err(e);
        assert_eq!(error.number, *number, "{e}: {error}");
    }
}

#[test]
fn string_split_has_an_ordinal_only_on_request() {
    let mut s = session();
    assert_eq!(rows(&mut s, "SELECT * FROM STRING_SPLIT('a,b', ',')"), ["a", "b"]);
    assert_eq!(rows(&mut s, "SELECT * FROM STRING_SPLIT('a,b', ',', 0)"), ["a", "b"]);
    assert_eq!(rows(&mut s, "SELECT * FROM STRING_SPLIT('a,b', ',', 1)"), ["a|1", "b|2"]);
    assert_eq!(rows(&mut s, "CREATE TABLE #q(v varchar(9)); INSERT #q SELECT * FROM STRING_SPLIT('a,b', ','); SELECT * FROM #q"), ["a", "b"]);
    for (call, number) in [("'a,b', ',', 2", 4199), ("'a,b', ',,'", 214), ("12, ','", 8116), ("'a'", 313), ("'a', ',', 1, 1", 8144)] {
        assert_eq!(s.execute_batch(&format!("SELECT * FROM STRING_SPLIT({call})")).expect_err(call).number, number, "{call}");
    }
    assert_eq!(s.execute_batch("SELECT ordinal FROM STRING_SPLIT('a,b', ',')").expect_err("ordinal").number, 207);
}

#[test]
fn shifts_and_bits() {
    all(&[
        ("1 + 1 << 2", "8"), ("1 << 1 + 3", "5"), ("1 << 1 * 3", "8"), ("7 & 1 << 1", "2"), ("-1 >> 28", "15"), ("~1 << 1", "-4"),
        ("RIGHT_SHIFT(CAST(-1 AS smallint), 1)", "32767"), ("LEFT_SHIFT(CAST(255 AS tinyint), 1)", "254"),
        ("LEFT_SHIFT(-1, 32)", "0"), ("LEFT_SHIFT(-1, -1)", "2147483647"), ("BIT_COUNT(CAST(-3 AS smallint))", "15"),
        ("CONVERT(varchar(20), LEFT_SHIFT(0x0102, 7), 1)", "0x8100"), ("CONVERT(varchar(20), 0xFF00FF >> 1, 1)", "0x7F807F"),
        ("CONVERT(varchar(20), SET_BIT(0x0102, 9), 1)", "0x0302"), ("BIT_COUNT(0x0102)", "2"),
    ]);
    refused(&[("GET_BIT(1, 32)", 9838), ("SET_BIT(0x01, 8)", 9838), ("SET_BIT(1, 1, 2)", 9839), ("LEFT_SHIFT(1, '1')", 8116),
        ("BIT_COUNT(CAST(1 AS bit))", 8116), ("1 << NULL", 8116)]);
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.sh(a int, b AS a << 1, c AS (a >> (1 + 2)) | 4)").unwrap();
    assert_eq!(rows(&mut s, "SELECT definition FROM sys.computed_columns WHERE object_id = OBJECT_ID('dbo.sh') ORDER BY column_id"),
        ["(left_shift([a],(1)))", "(right_shift([a],(1)+(2))|(4))"]);
}

#[test]
fn mathematics() {
    all(&[
        ("DEGREES(7), RADIANS(200), DEGREES(CAST(-1.25 AS smallmoney))", "401|3|-71.6197"),
        ("DEGREES(CAST(-2.125 AS decimal(9,3)))", "-121.753531465299943193"),
        ("STR(12.5), STR(-2.125, 8, 2), STR(1234.5678, 5, 1)", "        13|   -2.13| 1235"),
        ("STR(99.99, 4, 1), STR(0.05, 5, 1), STR(0.5, 1, 1), STR(1.45, 5, 1)", "****|  0.1|1|  1.5"),
        ("STR(1e30, 40)", "         1000000000000000000000000000000"),
        ("SQRT(''), EXP('')", "0|1"),
    ]);
    refused(&[("SIN('x')", 8114), ("SQUARE('x')", 8114), ("STR('x')", 8114), ("LOG('')", 3623), ("DEGREES(100000000)", 8115),
        ("POWER(0, -1)", 8134), ("POWER(-8e0, 0.5)", 3623), ("POWER(2, 5000)", 8115)]);
}

#[test]
fn text() {
    all(&[
        ("SOUNDEX('a b'), SOUNDEX('Ashcraft'), SOUNDEX('3abc'), SOUNDEX(N'éclair'), SOUNDEX('Pfister')", "A000|A226|0000|É246|P236"),
        ("CONVERT(varchar(30), '2024-02-29', 101), CONVERT(varchar(30), N'12.5', 1)", "2024-02-29|12.5"),
        ("QUOTENAME(0x41004200), UNICODE(0x4142), QUOTENAME(REPLICATE('a', 129))", "[AB]|16961|NULL"),
        ("SUBSTRING('abc', 2.9, 1), REPLICATE('abc', 2.9), CHOOSE(2.9, 'a', 'b'), CHARINDEX('b', 'abc', 1.5)", "b|abcabc|b|2"),
    ]);
    refused(&[("SUBSTRING('abc', '2', 1)", 8116), ("STUFF('abc', '1', 1, 'x')", 8116), ("TRIM(1)", 8116), ("PATINDEX('1', 1)", 8116),
        ("HASHBYTES('MD5', 1)", 8116), ("COMPRESS(1)", 8116), ("ISJSON(1)", 8116), ("JSON_VALUE(1, '$.a')", 8116),
        ("LEFT('abc', 5000000000)", 8115), ("CHAR('x')", 245)]);
}

#[test]
fn dates() {
    all(&[
        ("YEAR(3.5), DAY(CAST(2.5 AS money)), YEAR(''), DATEDIFF(hour, 0, 1.75)", "1900|3|1900|42"),
        ("CONVERT(varchar(30), DATEADD(hour, 1, 1.75), 121), DATENAME(month, 45000.5)", "1900-01-02 19:00:00.000|March"),
        ("EOMONTH('20240131', '1')", "2024-02-29"),
        ("CONVERT(varchar(40), CAST('2024-07-01 10:11:12.3456789' AS datetime2) AT TIME ZONE 'Central European Standard Time')",
            "2024-07-01 10:11:12.3456789 +02:00"),
        ("CONVERT(varchar(40), CAST('2024-03-31 02:30' AS datetime2(0)) AT TIME ZONE 'Central European Standard Time')", "2024-03-31 03:30:00 +02:00"),
        ("CONVERT(varchar(40), CAST('2024-10-27 02:30' AS datetime2(0)) AT TIME ZONE 'Central European Standard Time')", "2024-10-27 02:30:00 +02:00"),
    ]);
    refused(&[("YEAR(5000000000)", 8115), ("YEAR(CAST('10:00' AS time))", 9810), ("DATETRUNC(day, 1)", 8116), ("EOMONTH('x')", 241),
        ("DATEPART(tzoffset, 1)", 9810), ("SWITCHOFFSET(1, 0)", 206), ("SWITCHOFFSET('20240101', '+15:00')", 9812),
        ("TODATETIMEOFFSET('0001-01-01', '+05:00')", 9813), ("'2024-07-01' AT TIME ZONE 'UTC'", 8116),
        ("GETDATE() AT TIME ZONE 'Nowhere'", 9820)]);
}

#[test]
fn a_variant_converts_by_its_base_type() {
    all(&[("CAST(CAST(CAST(0x01 AS binary(2)) AS sql_variant) AS money)", "0.0256")]);
    for target in ["date", "datetime2", "uniqueidentifier", "time"] {
        refused(&[(&format!("CAST(CAST(9 AS sql_variant) AS {target})"), 529), (&format!("TRY_CAST(CAST(9 AS sql_variant) AS {target})"), 529)]);
    }
}
