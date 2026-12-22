//! ALTER COLUMN and assignments convert values like the server.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

fn values(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let sets = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    sets.flatten().flatten().map(SqlValue::to_display_string).collect()
}

#[test]
fn alter_column_converts_the_rows() {
    let mut s = session();
    for (from, value, to, expected) in [
        ("money", "2.5", "int", "3"),
        ("money", "12.3456", "varchar(20)", "12.35"),
        ("smallmoney", "2.5", "char(6)", "  2.50"),
        ("float", "1.5", "nvarchar(10)", "1.5"),
        ("date", "'2024-03-04'", "varchar(20)", "2024-03-04"),
        ("datetime", "'2024-03-04T05:06:07'", "varchar(30)", "Mar  4 2024  5:06AM"),
        ("int", "2", "datetime", "1900-01-03 00:00:00.000"),
        ("int", "258", "varbinary(4)", "0x00000102"),
        ("varbinary(4)", "0x0102", "int", "258"),
        ("varbinary(4)", "0x4142", "char(3)", "AB "),
        ("varchar(9)", "'text'", "sql_variant", "text"),
        ("xml", "'<a/>'", "varchar(max)", "<a/>"),
    ] {
        s.execute_batch(&format!("CREATE TABLE dbo.t(k int, c {from}); INSERT dbo.t VALUES (1, {value}), (2, NULL)")).unwrap();
        s.execute_batch(&format!("ALTER TABLE dbo.t ALTER COLUMN c {to}")).unwrap_or_else(|e| panic!("{from} to {to}: {e}"));
        assert_eq!(values(&mut s, "SELECT CAST(c AS varchar(30)) FROM dbo.t WHERE k = 1").len(), 1);
        let shown = values(&mut s, "SELECT c FROM dbo.t ORDER BY k");
        assert_eq!(shown[1], "NULL", "{from} to {to}");
        if to == "datetime" {
            assert!(shown[0].starts_with("1900-01-03"), "{}", shown[0]);
        } else {
            assert_eq!(shown[0].to_uppercase(), expected.to_uppercase(), "{from} to {to}");
        }
        s.execute_batch("DROP TABLE dbo.t").unwrap();
    }
}

#[test]
fn binary_values_become_text_in_every_character_column() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.t(c char(4), v varchar(4), n nvarchar(4))").unwrap();
    s.execute_batch("INSERT dbo.t VALUES (0x4142, 0x41424344, 0x41004200)").unwrap();
    assert_eq!(values(&mut s, "SELECT c, v, n FROM dbo.t WHERE c = 'AB' AND v = 'ABCD' AND n = N'AB'"), ["AB  ", "ABCD", "AB"]);
    let error = s.execute_batch("INSERT dbo.t(v) VALUES (0x4142434445)").unwrap_err();
    assert_eq!(error.number, 2628);
    assert!(error.message.ends_with("Truncated value: ''."), "{}", error.message);
}
