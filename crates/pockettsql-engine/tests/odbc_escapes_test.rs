//! ODBC escapes, seeded RAND and COMPRESS, as measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<SqlValue>> {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    out.into_iter().flat_map(|o| match o { ExecOutput::ResultSet(r) => r.rows, _ => Vec::new() }).collect()
}

fn error(s: &mut Session, sql: &str) -> (i32, String) {
    match s.execute_batch(sql) {
        Err(e) => (e.number, e.message.to_string()),
        Ok(out) => out.iter().find_map(|o| match o { ExecOutput::Error(e) => Some((e.number, e.message.to_string())), _ => None })
            .unwrap_or_else(|| panic!("{sql} did not fail")),
    }
}

#[test]
fn odbc_functions_give_the_values_of_the_server() {
    let mut s = session();
    for (call, value) in [
        ("BIT_LENGTH(N'ab')", "32"), ("OCTET_LENGTH(N'ab')", "4"), ("CONCAT('a', 'b')", "ab"),
        ("INSERT('abcdef', 2, 3, 'ZZ')", "aZZef"), ("LOCATE('b', 'abcb')", "2"), ("LOCATE('b', 'abcb', 3)", "4"),
        ("REPEAT('ab', 2)", "abab"), ("TRUNCATE(1.55, 1)", "1.50"), ("TRUNCATE(157, -1)", "150"), ("MOD(7, 3)", "1"),
        ("DAYNAME({d '2024-05-02'})", "Thursday"), ("MONTHNAME({d '2024-05-02'})", "May"),
        ("DAYOFWEEK({d '2024-05-02'})", "5"), ("EXTRACT(MINUTE FROM {ts '2024-05-02 03:04:05'})", "4"),
        ("TIMESTAMPDIFF(SQL_TSI_FRAC_SECOND, {ts '2024-05-02 03:04:05'}, {ts '2024-05-02 03:04:06'})", "1000"),
        ("TIMESTAMPDIFF(SQL_TSI_QUARTER, {d '2024-05-02'}, {d '2025-07-09'})", "5"),
        ("CONVERT('1.23456', SQL_DECIMAL)", "1.2346"), ("CONVERT(1.55, SQL_INTEGER)", "1"),
        ("DATABASE()", "master"), ("UCASE({fn CONCAT('a', 'b')})", "AB"), ("IFNULL(NULL, 'x')", "x"),
    ] {
        let sql = format!("SELECT CONVERT(varchar(50), {{fn {call}}})");
        assert_eq!(rows(&mut s, &sql), [[SqlValue::String(value.into())]], "{call}");
    }
    assert_eq!(rows(&mut s, "SELECT CONVERT(varchar(30), {fn TIMESTAMPADD(SQL_TSI_WEEK, 1, {ts '2024-05-02 03:04:05'})}, 121)"),
        [[SqlValue::String("2024-05-09 03:04:05.000".into())]]);
    assert_eq!(rows(&mut s, "SELECT {fn CONCAT('a', NULL)}, {fn REPEAT('ab', -1)}"), [[SqlValue::Null, SqlValue::Null]]);
    assert_eq!(rows(&mut s, "SELECT LEN({fn CURDATE()}), LEN({fn CURTIME()}), LEN({fn CURRENT_TIME(0)}), LEN({fn CURRENT_TIME(7)}), LEN({fn CURRENT_TIMESTAMP(0)}), LEN({fn CURRENT_TIMESTAMP})"),
        [[10, 12, 8, 16, 19, 23].map(SqlValue::Int)]);
    assert_eq!(rows(&mut s, "SELECT 1 WHERE 'a%' LIKE 'a!%' {escape '!'} AND 'ab' NOT LIKE 'a!%' {escape '!'}"), [[SqlValue::Int(1)]]);
}

#[test]
fn odbc_functions_give_the_errors_of_the_server() {
    let mut s = session();
    for (call, number, message) in [
        ("GETDATE()", 195, "'GETDATE' is not a recognized built-in function name."),
        ("COUNT(1)", 195, "'COUNT' is not a recognized built-in function name."),
        ("COALESCE(NULL, 1)", 156, "Incorrect syntax near the keyword 'COALESCE'."),
        ("{fn UCASE('a')}", 102, "Incorrect syntax near '{'."),
        ("dbo.x(1)", 102, "Incorrect syntax near '.'."),
        ("MOD(7)", 174, "The MOD function requires 2 argument(s)."),
        ("LOCATE('a')", 189, "The LOCATE function requires 2 to 3 arguments."),
        ("TIMESTAMPADD(day, 1, {d '2024-05-02'})", 155, "'day' is not a recognized TIMESTAMPADD option."),
        ("CONVERT(1, INT)", 155, "'INT' is not a recognized ODBC datatype option."),
        ("EXTRACT(QUARTER FROM {d '2024-05-02'})", 102, "Incorrect syntax near 'QUARTER'."),
        ("CONCAT(1, 'b')", 402, "The data types int and varchar are incompatible in the concat operator."),
        ("CONCAT(1, 2)", 8117, "Operand data type int is invalid for concat operator."),
    ] {
        assert_eq!(error(&mut s, &format!("SELECT {{fn {call}}} a")), (number, message.to_string()), "{call}");
    }
}

#[test]
fn a_seed_gives_the_numbers_of_the_server() {
    let mut s = session();
    let numbers = |s: &mut Session, sql: &str| -> Vec<f64> {
        rows(s, sql).into_iter().flatten().map(|v| match v { SqlValue::Float(v) => v, other => panic!("{other:?}") }).collect()
    };
    assert_eq!(numbers(&mut s, "SELECT RAND(1); SELECT RAND(); SELECT RAND(); SELECT RAND(); SELECT RAND()"),
        [0.7135919932129235, 0.47224141500963573, 0.9439961129122694, 0.0088524383111658, 0.343443392823765]);
    assert_eq!(numbers(&mut s, "SELECT RAND(7), RAND(), RAND(); SELECT RAND()"),
        [0.7137037910404728, 0.9457197353968156, 0.7057602239353887, 0.23787342520588012]);
    assert_eq!(numbers(&mut s, "SELECT RAND(i) FROM (VALUES (1), (2), (3)) v(i); SELECT RAND()"),
        [0.7135919932129235, 0.7136106261841817, 0.71362925915544, 0.9634008507199922]);
    assert_eq!(numbers(&mut s, "SELECT RAND(42) FROM (VALUES (1), (2), (3)) v(i); SELECT RAND()"),
        [0.7143559450345097, 0.7143559450345097, 0.7143559450345097, 0.041009986028273604]);
    assert_eq!(numbers(&mut s, "SELECT RAND(0), RAND(-1), RAND(2147483647), RAND(2147483562), RAND(1000000)"),
        [0.9435973904241444, 0.7135919932129235, 0.9435973904241444, 0.7135547277360684, 0.3465448530783005]);
    assert_eq!(error(&mut s, "SELECT RAND(2147483648)").0, 8115);
}

#[test]
fn compress_keeps_an_empty_value() {
    let mut s = session();
    assert_eq!(rows(&mut s, "SELECT COMPRESS(''), COMPRESS(0x), DECOMPRESS(0x), CAST(DECOMPRESS(COMPRESS('abc')) AS varchar(9))"),
        [[SqlValue::Binary(vec![]), SqlValue::Binary(vec![]), SqlValue::Binary(vec![]), SqlValue::String("abc".into())]]);
    assert_eq!(error(&mut s, "SELECT DECOMPRESS(0x01)").0, 9826);
}
