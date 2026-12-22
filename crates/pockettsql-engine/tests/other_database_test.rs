//! Names with a database belong to that database, and never to a similar
//! object of the current one.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn rows(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let sets = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    sets.flatten().map(|row| row.iter().map(SqlValue::to_display_string).collect::<Vec<_>>().join("|")).collect()
}

/// Both databases have the same names with other contents.
fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE DATABASE there").unwrap();
    for database in ["master", "there"] {
        s.execute_batch(&format!("USE {database}; CREATE TABLE dbo.t(id int, v varchar(20)); INSERT dbo.t VALUES (1, '{database}')")).unwrap();
        for sql in [
            "CREATE VIEW dbo.v AS SELECT id, v FROM t",
            "CREATE VIEW dbo.nested AS SELECT id, v, DB_NAME() AS d FROM dbo.v WHERE id IN (SELECT id FROM t)",
            "CREATE FUNCTION dbo.f(@a int) RETURNS varchar(20) AS BEGIN RETURN (SELECT MAX(v) FROM dbo.t) END",
            "CREATE FUNCTION dbo.i(@a int) RETURNS TABLE AS RETURN SELECT id, v FROM dbo.t WHERE id = @a",
            "CREATE SYNONYM dbo.s FOR dbo.t",
        ] {
            s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
    s.execute_batch("USE master").unwrap();
    s
}

#[test]
fn reads_stay_in_the_named_database() {
    let mut s = session();
    for (sql, expected) in [
        ("SELECT v FROM there.dbo.v", "there"),
        ("SELECT v, d FROM there.dbo.nested", "there|there"),
        ("SELECT v, d FROM dbo.nested", "master|master"),
        ("SELECT there.dbo.f(1), dbo.f(1)", "there|master"),
        ("SELECT v FROM there.dbo.i(1)", "there"),
        ("SELECT v FROM there.dbo.s", "there"),
        ("SELECT a.v, b.v FROM dbo.v a JOIN there.dbo.v b ON b.id = a.id", "master|there"),
        ("WITH t AS (SELECT 1 AS id, 'cte' AS v) SELECT x.v, t.v FROM dbo.v x JOIN t ON t.id = x.id", "master|cte"),
    ] {
        assert_eq!(rows(&mut s, sql), [expected], "{sql}");
    }
    s.execute_batch("DROP VIEW dbo.nested; EXEC there..sp_executesql N'DROP VIEW dbo.v'").unwrap();
    assert_eq!(s.execute_batch("SELECT * FROM there.dbo.v").unwrap_err().number, 208);
}

#[test]
fn writes_go_to_the_named_database() {
    let mut s = session();
    s.execute_batch("INSERT there.dbo.v VALUES (2, 'new')").unwrap();
    s.execute_batch("UPDATE there.dbo.v SET v = 'changed' WHERE id = 2").unwrap();
    s.execute_batch("UPDATE x SET v = m.v FROM there.dbo.t x JOIN dbo.t m ON m.id = x.id").unwrap();
    s.execute_batch("MERGE there.dbo.t AS x USING dbo.t AS m ON m.id = x.id + 1 WHEN NOT MATCHED THEN INSERT VALUES (3, m.v);").unwrap();
    s.execute_batch("SELECT * INTO there.dbo.made FROM dbo.t").unwrap();
    s.execute_batch("INSERT dbo.t OUTPUT inserted.* INTO there.dbo.made VALUES (4, 'both')").unwrap();
    assert_eq!(rows(&mut s, "SELECT id, v FROM there.dbo.t ORDER BY id"), ["1|master", "2|changed", "3|master"]);
    assert_eq!(rows(&mut s, "SELECT id, v FROM there.dbo.made ORDER BY id"), ["1|master", "4|both"]);
    assert_eq!(rows(&mut s, "SELECT id, v FROM dbo.t ORDER BY id"), ["1|master", "4|both"]);
    s.execute_batch("CREATE INDEX i ON there.dbo.made(id); ALTER TABLE there.dbo.made ADD x int; TRUNCATE TABLE there.dbo.made; DROP TABLE there.dbo.made").unwrap();
    assert_eq!(rows(&mut s, "SELECT DB_NAME()"), ["master"]);
}

#[test]
fn triggers_of_the_other_database_run_there_or_the_statement_fails() {
    let mut s = session();
    s.execute_batch("USE there; CREATE TABLE dbo.seen(what varchar(40))").unwrap();
    s.execute_batch("CREATE TRIGGER dbo.tr ON dbo.t AFTER INSERT AS INSERT dbo.seen SELECT CONCAT(DB_NAME(), id) FROM inserted").unwrap();
    s.execute_batch("USE master; CREATE TABLE #mine(id int); INSERT #mine VALUES (7)").unwrap();
    s.execute_batch("INSERT there.dbo.t SELECT id, 'x' FROM #mine").unwrap();
    assert_eq!(rows(&mut s, "SELECT what FROM there.dbo.seen"), ["there7"]);
    assert_eq!(rows(&mut s, "SELECT id FROM #mine"), ["7"]);
    s.execute_batch("BEGIN TRAN").unwrap();
    assert_eq!(s.execute_batch("INSERT there.dbo.t VALUES (8, 'y')").unwrap_err().number, 50000);
    s.execute_batch("UPDATE there.dbo.t SET v = 'z' WHERE id = 7; COMMIT").unwrap();
    assert_eq!(rows(&mut s, "SELECT id, v FROM there.dbo.t ORDER BY id"), ["1|there", "7|z"]);
}
