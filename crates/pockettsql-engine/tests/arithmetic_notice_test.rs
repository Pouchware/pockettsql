//! Arithmetic errors that give NULL and a message, silent truncation, and the
//! errors of INSERT ... EXEC. The values are from SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

const OFF: &str = "SET ANSI_WARNINGS OFF; SET ARITHABORT OFF;";

fn session(setup: &str) -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch(setup).unwrap();
    s
}

/// The rows and the numbers of the messages, in the order they are sent.
fn run(s: &mut Session, sql: &str) -> Vec<String> {
    s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")).iter().flat_map(|o| match o {
        ExecOutput::ResultSet(set) => set.rows.iter()
            .map(|r| r.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(" ")).collect(),
        ExecOutput::Message(m) => vec![format!("#{}", m.number)],
        ExecOutput::Error(e) => vec![format!("!{}", e.number)],
        _ => Vec::new(),
    }).collect()
}

#[test]
fn a_suppressed_error_sends_one_message_of_each_kind() {
    let mut s = session(OFF);
    for (sql, expected) in [
        ("SELECT 1/0", vec!["NULL", "#3607"]),
        ("SELECT LOG(0), 1/0, CAST(999 AS tinyint)", vec!["NULL NULL NULL", "#3606", "#3607", "#3622"]),
        ("SELECT v / (v - v) FROM (VALUES (1), (2)) t(v)", vec!["NULL", "NULL", "#3607"]),
        ("SELECT SUM(v) FROM (VALUES (2147483647), (1)) t(v)", vec!["NULL", "#3606"]),
        ("SELECT EXP(1000), POWER(10e0, 400), SQUARE(1e200)", vec!["NULL NULL NULL", "#3606"]),
        ("SELECT CAST('2024-02-30' AS datetime)", vec!["NULL", "#3606"]),
        ("DECLARE @i tinyint; SET @i = 999; SELECT @i", vec!["#3606", "NULL"]),
        ("IF 1/0 = 1 SELECT 1 ELSE SELECT 2", vec!["#3607", "2"]),
        // ARITHIGNORE does not hide the warning of a floating point operation.
        ("SET ARITHIGNORE ON; SELECT SQRT(-1), 1/0; SET ARITHIGNORE OFF", vec!["NULL NULL", "#3622"]),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
    assert_eq!(s.execute_batch("SELECT CAST('x' AS int)").unwrap_err().number, 245);
    s.execute_batch("SET ARITHABORT ON").unwrap();
    assert_eq!(s.execute_batch("SELECT 1/0").unwrap_err().number, 8134);
}

#[test]
fn text_is_cut_silently_without_ansi_warnings() {
    let mut s = session("CREATE TABLE dbo.w(v varchar(2), n nvarchar(2), b varbinary(2)); SET ANSI_WARNINGS OFF");
    assert_eq!(run(&mut s, "INSERT dbo.w VALUES ('abc', N'abc', 0x010203); SELECT v, n, DATALENGTH(b) FROM dbo.w"), ["ab ab 2"]);
    assert_eq!(run(&mut s, "UPDATE dbo.w SET v = 'pqr'; SELECT v FROM dbo.w"), ["pq"]);
    assert_eq!(run(&mut s, "DECLARE @t TABLE(v varchar(2)); INSERT @t VALUES ('abc'); SELECT v FROM @t"), ["ab"]);
    s.execute_batch("SET ANSI_WARNINGS ON").unwrap();
    assert_eq!(s.execute_batch("INSERT dbo.w(v) VALUES ('abc')").unwrap_err().number, 2628);
}

#[test]
fn insert_exec_has_its_own_errors() {
    let mut s = session("CREATE TABLE dbo.ie(t tinyint, v varchar(2), b varbinary(9), d date)");
    for (sql, number, text) in [
        ("INSERT dbo.ie(t) EXEC('SELECT 999')", 8114, "Error converting data type int to tinyint."),
        ("INSERT dbo.ie(d) EXEC('SELECT ''x''')", 8114, "Error converting data type varchar to date."),
        ("INSERT dbo.ie(v) EXEC('SELECT ''abc''')", 8152, "String or binary data would be truncated."),
    ] {
        let e = s.execute_batch(sql).expect_err(sql);
        assert_eq!((e.number, e.message.as_str()), (number, text), "{sql}");
    }
    let caught = "END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE(); END CATCH; IF @@TRANCOUNT > 0 ROLLBACK;";
    for (sql, expected) in [
        ("INSERT dbo.ie(b) EXEC('SELECT ''x''')", "257 1"),
        ("INSERT dbo.ie(t, v) EXEC('SELECT 1')", "213 -1"),
        ("INSERT dbo.ie(t) EXEC('SELECT 999')", "8114 -1"),
    ] {
        assert_eq!(run(&mut s, &format!("BEGIN TRAN; BEGIN TRY {sql}; {caught}")), [expected], "{sql}");
    }
}
