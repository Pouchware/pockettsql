//! Disabled constraints and keys leave storage and come back from the catalog.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

fn run(session: &mut Session, sql: &str) {
    session.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn error(session: &mut Session, sql: &str) -> i32 {
    match session.execute_batch(sql) {
        Ok(_) => panic!("{sql} succeeded"),
        Err(e) => e.number,
    }
}

fn values(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let sets = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    sets.flatten().flatten().map(SqlValue::to_display_string).collect()
}

#[test]
fn writes_ignore_disabled_constraints_in_transactions_triggers_and_merge() {
    let mut s = session();
    run(&mut s, "CREATE TABLE dbo.p(id int PRIMARY KEY); INSERT dbo.p VALUES (1), (2)");
    run(&mut s, "CREATE TABLE dbo.c(id int PRIMARY KEY, p int CONSTRAINT fk REFERENCES dbo.p(id) ON DELETE CASCADE,
        q int CONSTRAINT ck CHECK (q > 0), r int CONSTRAINT ck2 CHECK (r > 0)); INSERT dbo.c VALUES (1, 1, 1, 1)");
    run(&mut s, "ALTER TABLE dbo.c NOCHECK CONSTRAINT fk; ALTER TABLE dbo.c NOCHECK CONSTRAINT ck");
    run(&mut s, "BEGIN TRAN; INSERT dbo.c VALUES (2, 99, -1, 1); DELETE dbo.p WHERE id = 1; COMMIT");
    assert_eq!(error(&mut s, "INSERT dbo.c VALUES (3, 99, -1, -1)"), 547);
    s.execute_batch("CREATE TRIGGER dbo.tr ON dbo.c AFTER INSERT AS SET NOCOUNT ON").unwrap();
    run(&mut s, "MERGE dbo.c t USING (SELECT 3 AS id) s ON t.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (3, 98, -1, 1);");
    assert_eq!(values(&mut s, "SELECT id FROM dbo.c ORDER BY id"), ["1", "2", "3"]);
    assert_eq!(error(&mut s, "ALTER TABLE dbo.c WITH CHECK CHECK CONSTRAINT ALL"), 547);
    // Rows that were not checked stay. New rows are checked again.
    run(&mut s, "ALTER TABLE dbo.c CHECK CONSTRAINT ALL");
    assert_eq!(error(&mut s, "INSERT dbo.c VALUES (4, 97, 1, 1)"), 547);
    assert_eq!(error(&mut s, "INSERT dbo.c VALUES (4, 2, -1, 1)"), 547);
    run(&mut s, "INSERT dbo.c VALUES (4, 2, 1, 1); DELETE dbo.p WHERE id = 2");
    assert_eq!(values(&mut s, "SELECT id FROM dbo.c ORDER BY id"), ["1", "2", "3"]);
    run(&mut s, "ALTER TABLE dbo.c NOCHECK CONSTRAINT ALL; ALTER TABLE dbo.c DROP CONSTRAINT fk, ck");
    assert_eq!(values(&mut s, "SELECT name FROM sys.objects WHERE parent_object_id = OBJECT_ID('dbo.c') AND type IN ('C', 'F')"), ["ck2"]);
}

#[test]
fn a_disabled_key_accepts_duplicates_until_it_is_rebuilt() {
    for (key, column) in [("uq", "v"), ("pk", "id")] {
        let mut s = session();
        run(&mut s, "CREATE TABLE dbo.p(id int NOT NULL CONSTRAINT pk PRIMARY KEY NONCLUSTERED, v int NOT NULL CONSTRAINT uq UNIQUE)");
        run(&mut s, "INSERT dbo.p VALUES (1, 1), (2, 2)");
        run(&mut s, &format!("CREATE TABLE dbo.c(x int CONSTRAINT fk REFERENCES dbo.p({column})); INSERT dbo.c VALUES (1)"));
        let out = s.execute_batch(&format!("ALTER INDEX {key} ON dbo.p DISABLE")).unwrap();
        assert!(out.iter().any(|o| matches!(o, ExecOutput::Message(m) if m.number == 1992)), "{key}");
        run(&mut s, "INSERT dbo.c VALUES (50); DELETE dbo.p WHERE id = 2");
        run(&mut s, if key == "uq" { "INSERT dbo.p VALUES (3, 1)" } else { "INSERT dbo.p VALUES (1, 3)" });
        assert_eq!(error(&mut s, "ALTER TABLE dbo.c CHECK CONSTRAINT fk"), 1989);
        assert_eq!(error(&mut s, &format!("ALTER INDEX {key} ON dbo.p REBUILD")), 1505);
        run(&mut s, &format!("DELETE TOP (1) dbo.p; ALTER INDEX {key} ON dbo.p REBUILD"));
        assert_eq!(error(&mut s, "INSERT dbo.p SELECT * FROM dbo.p"), 2627);
        assert_eq!(values(&mut s, "SELECT CAST(is_disabled AS int) FROM sys.foreign_keys"), ["1"]);
        run(&mut s, &format!("ALTER INDEX {key} ON dbo.p DISABLE; DROP TABLE dbo.c; ALTER TABLE dbo.p DROP CONSTRAINT {key}"));
    }
}

#[test]
fn a_failed_batch_keeps_the_state_of_the_constraints() {
    let mut s = session();
    run(&mut s, "CREATE TABLE dbo.t(a int CONSTRAINT ck CHECK (a > 0), b int CONSTRAINT uq UNIQUE)");
    run(&mut s, "BEGIN TRAN; ALTER TABLE dbo.t NOCHECK CONSTRAINT ck; ALTER INDEX uq ON dbo.t DISABLE; INSERT dbo.t VALUES (-1, 1), (-1, 1); ROLLBACK");
    assert_eq!(error(&mut s, "INSERT dbo.t VALUES (-1, 1)"), 547);
    assert_eq!(error(&mut s, "INSERT dbo.t VALUES (1, 1), (1, 1)"), 2627);
}

#[test]
fn create_table_numbers_indexes_from_the_last_to_the_first() {
    let mut s = session();
    run(&mut s, "CREATE TABLE dbo.t(a int NOT NULL CONSTRAINT p PRIMARY KEY NONCLUSTERED, b int CONSTRAINT u1 UNIQUE, c int INDEX i1,
        CONSTRAINT u2 UNIQUE (c), INDEX i2 (a))");
    assert_eq!(values(&mut s, "SELECT name FROM sys.indexes WHERE object_id = OBJECT_ID('dbo.t') AND index_id > 1 ORDER BY index_id"),
        ["i2", "u2", "i1", "u1", "p"]);
}
