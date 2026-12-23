//! Temporary objects belong to the session, whatever its permissions are.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

fn values(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let sets = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    sets.flatten().map(|row| SqlValue::to_display_string(&row[0])).collect()
}

#[test]
fn a_user_without_permissions_changes_its_temporary_objects() {
    let mut s = session();
    s.execute_batch("CREATE USER lowuser WITHOUT LOGIN; CREATE TABLE dbo.kept(a int)").unwrap();
    s.execute_batch("EXECUTE AS USER = 'lowuser'").unwrap();
    for sql in [
        "CREATE TABLE #p(a int NOT NULL, b int)",
        "CREATE INDEX i ON #p(b)",
        "ALTER INDEX i ON #p REBUILD",
        "ALTER TABLE #p ADD CONSTRAINT pk_p PRIMARY KEY (a)",
        "INSERT #p VALUES (1, 2)",
        "DROP INDEX i ON #p",
        "TRUNCATE TABLE #p",
        "DROP TABLE #p",
        "CREATE TABLE ##g(a int)",
        "DROP TABLE ##g",
        "CREATE PROCEDURE #five AS SELECT 5",
    ] {
        s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert_eq!(values(&mut s, "EXEC #five"), ["5"]);
    for (sql, number) in [
        ("CREATE TABLE dbo.other(a int)", 262),
        ("SELECT 1 AS a INTO dbo.other", 262),
        ("ALTER TABLE dbo.kept ADD b int", 1088),
        ("TRUNCATE TABLE dbo.kept", 1088),
        ("CREATE INDEX i ON dbo.kept(a)", 1088),
        ("DROP TABLE dbo.kept", 3701),
    ] {
        assert_eq!(s.execute_batch(sql).unwrap_err().number, number, "{sql}");
    }
}

#[test]
fn index_and_statistics_statements_find_their_target() {
    let mut s = session();
    for table in ["dbo.t", "#t"] {
        s.execute_batch(&format!("CREATE TABLE {table}(a int NOT NULL CONSTRAINT pk_t PRIMARY KEY, b int); CREATE INDEX i ON {table}(b)")).unwrap();
        for (sql, number) in [
            ("ALTER INDEX i ON {t} REBUILD", 0),
            ("ALTER INDEX pk_t ON {t} REORGANIZE", 0),
            ("ALTER INDEX ALL ON {t} REBUILD", 0),
            ("ALTER INDEX nope ON {t} REBUILD", 2727),
            ("ALTER INDEX i ON {t}x REBUILD", 1088),
            ("CREATE STATISTICS st ON {t}(b)", 0),
            ("CREATE STATISTICS st ON {t}(b)", 1927),
            ("CREATE STATISTICS i ON {t}(b)", 1927),
            ("CREATE STATISTICS s2 ON {t}(zz)", 1911),
            ("CREATE STATISTICS s2 ON {t}x(b)", 1088),
            ("UPDATE STATISTICS {t}", 0),
            ("UPDATE STATISTICS {t}x", 2706),
            ("DROP STATISTICS {t}.st", 0),
            ("DROP STATISTICS {t}.st", 3701),
            ("DROP STATISTICS {t}x.st", 3701),
        ] {
            let sql = sql.replace("{t}", table);
            assert_eq!(s.execute_batch(&sql).map_or_else(|e| e.number, |_| 0), number, "{sql}");
        }
    }
}

#[test]
fn constraints_and_indexes_of_a_temporary_table_can_be_disabled() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE #t(a int CONSTRAINT ck CHECK (a > 0), b int CONSTRAINT uq UNIQUE, c int); CREATE UNIQUE INDEX ix ON #t(c)").unwrap();
    s.execute_batch("ALTER TABLE #t NOCHECK CONSTRAINT ck; ALTER INDEX uq ON #t DISABLE; ALTER INDEX ix ON #t DISABLE").unwrap();
    s.execute_batch("BEGIN TRAN; INSERT #t VALUES (-1, 1, 1), (-1, 1, 1); COMMIT").unwrap();
    assert_eq!(s.execute_batch("ALTER INDEX uq ON #t REBUILD").unwrap_err().number, 1505);
    assert_eq!(s.execute_batch("ALTER INDEX ix ON #t REBUILD").unwrap_err().number, 1505);
    assert_eq!(s.execute_batch("ALTER TABLE #t WITH CHECK CHECK CONSTRAINT ck").unwrap_err().number, 547);
    s.execute_batch("DELETE TOP (1) #t; ALTER INDEX ALL ON #t REBUILD; ALTER TABLE #t CHECK CONSTRAINT ALL; ALTER TABLE #t REBUILD").unwrap();
    assert_eq!(s.execute_batch("INSERT #t VALUES (-1, 2, 2)").unwrap_err().number, 547);
    assert_eq!(s.execute_batch("INSERT #t VALUES (1, 1, 2)").unwrap_err().number, 2627);
    assert_eq!(s.execute_batch("INSERT #t VALUES (1, 2, 1)").unwrap_err().number, 2601);
}
