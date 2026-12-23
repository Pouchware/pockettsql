//! Keys that rows of one statement exchange, and which of two errors comes
//! first. The values are from SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session(setup: &str) -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch(setup).unwrap();
    s
}

fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let set = out.iter().rev().find_map(|o| match o {
        ExecOutput::ResultSet(set) => Some(set),
        _ => None,
    }).unwrap();
    set.rows.iter().map(|r| r.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(" ")).collect()
}

fn error(s: &mut Session, sql: &str) -> (i32, String) {
    let e = s.execute_batch(sql).expect_err(sql);
    (e.number, e.message.clone())
}

const SHIFT: &str = "CREATE TABLE dbo.t(id int NOT NULL PRIMARY KEY, u int UNIQUE, c int CHECK (c < 50));
INSERT dbo.t VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3);";

#[test]
fn an_update_checks_unique_keys_after_the_last_row() {
    let mut s = session(SHIFT);
    let read = "SELECT * FROM dbo.t ORDER BY id";
    for (sql, expected) in [
        ("UPDATE dbo.t SET u = u + 1", ["1 2 1", "2 3 2", "3 4 3"]),
        ("UPDATE dbo.t SET id = id + 1", ["2 2 1", "3 3 2", "4 4 3"]),
        ("UPDATE dbo.t SET id = id - 1, u = u - 1", ["1 1 1", "2 2 2", "3 3 3"]),
        // Two rows exchange their keys.
        ("UPDATE dbo.t SET id = 4 - id", ["1 3 3", "2 2 2", "3 1 1"]),
        ("UPDATE dbo.t SET u = CASE u WHEN 1 THEN NULL WHEN 2 THEN 1 ELSE 2 END", ["1 2 3", "2 1 2", "3 NULL 1"]),
        ("UPDATE dbo.t SET u = CASE id WHEN 1 THEN NULL WHEN 2 THEN 2 ELSE 1 END", ["1 NULL 3", "2 2 2", "3 1 1"]),
        ("UPDATE x SET u = ISNULL(x.u, 0) + 1 FROM dbo.t x JOIN dbo.t y ON y.id = x.id", ["1 1 3", "2 3 2", "3 2 1"]),
        ("MERGE dbo.t t USING (VALUES (1), (2), (3)) s(i) ON s.i = t.id WHEN MATCHED THEN UPDATE SET id = t.id % 3 + 1;",
            ["1 2 1", "2 1 3", "3 3 2"]),
    ] {
        let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert!(matches!(out.last(), Some(ExecOutput::RowCount { count: 3, .. })), "{sql}: {out:?}");
        assert_eq!(rows(&mut s, read), expected, "{sql}");
    }
    // The error names the key that really repeats, and nothing changes.
    let (number, message) = error(&mut s, "UPDATE dbo.t SET u = CASE id WHEN 1 THEN 3 ELSE 7 END");
    assert_eq!(number, 2627);
    assert!(message.ends_with("The duplicate key value is (7)."), "{message}");
    assert_eq!(rows(&mut s, read), ["1 2 1", "2 1 3", "3 3 2"]);
    assert_eq!(error(&mut s, "UPDATE dbo.t SET u = u + 1, c = c + 48").0, 547);
    assert_eq!(rows(&mut s, "UPDATE dbo.t SET u = u + 1 OUTPUT deleted.id, inserted.u").len(), 3);
}

#[test]
fn a_shifted_key_reaches_triggers_history_and_references() {
    let mut s = session(SHIFT);
    s.execute_batch("CREATE TABLE dbo.k(id int NOT NULL PRIMARY KEY, p int REFERENCES dbo.t(id) ON UPDATE CASCADE);
        INSERT dbo.k VALUES (1, 1), (2, 2), (3, 3);
        CREATE TABLE dbo.l(s varchar(50))").unwrap();
    s.execute_batch("CREATE TRIGGER dbo.tt ON dbo.t AFTER UPDATE AS INSERT dbo.l
        SELECT CONCAT((SELECT SUM(id * id) FROM inserted), '/', (SELECT SUM(id * id) FROM deleted), '/', @@ROWCOUNT)").unwrap();
    s.execute_batch("UPDATE dbo.t SET id = id + 1").unwrap();
    assert_eq!(rows(&mut s, "SELECT p FROM dbo.k ORDER BY id"), ["2", "3", "4"]);
    assert_eq!(rows(&mut s, "SELECT s FROM dbo.l"), ["29/14/3"]);
}

#[test]
fn merge_deletes_a_row_once_and_frees_its_key() {
    let mut s = session(SHIFT);
    s.execute_batch("MERGE dbo.t t USING (VALUES (1), (1)) s(i) ON s.i = t.id WHEN MATCHED THEN DELETE;").unwrap();
    assert_eq!(rows(&mut s, "SELECT id FROM dbo.t ORDER BY id"), ["2", "3"]);
    s.execute_batch("MERGE dbo.t t USING (VALUES (9), (2)) s(i) ON s.i = t.id WHEN MATCHED THEN DELETE
        WHEN NOT MATCHED THEN INSERT VALUES (9, 2, 1);").unwrap();
    assert_eq!(rows(&mut s, "SELECT id, u FROM dbo.t ORDER BY id"), ["3 3", "9 2"]);
}

#[test]
fn several_repeated_keys_name_the_first_index() {
    let mut s = session("CREATE TABLE dbo.m(id int NOT NULL PRIMARY KEY, u int CONSTRAINT u1 UNIQUE, c int);
        CREATE UNIQUE INDEX f ON dbo.m(c); INSERT dbo.m VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3), (4, 4, 4)");
    for (sql, number, value) in [
        ("UPDATE dbo.m SET u = 1, c = 1 WHERE id = 2", 2627, "(1)."),
        ("UPDATE dbo.m SET id = CASE id WHEN 4 THEN 1 ELSE id END, u = 5", 2627, "(1)."),
        ("UPDATE dbo.m SET c = CASE WHEN id > 2 THEN 7 ELSE 8 END", 2601, "(7)."),
        ("MERGE dbo.m t USING (VALUES (1), (9)) s(i) ON s.i = t.id WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES (2, 2, 2);",
            2627, "(2)."),
    ] {
        let (found, message) = error(&mut s, sql);
        assert!(found == number && message.ends_with(value), "{sql}: {found} {message}");
    }
}

#[test]
fn merge_refuses_repeated_and_misplaced_clauses() {
    let mut s = session("CREATE TABLE dbo.m(id int, c int)");
    for (clauses, number) in [
        ("WHEN MATCHED AND s.i = 1 THEN DELETE WHEN MATCHED THEN DELETE", 10714),
        ("WHEN NOT MATCHED AND s.i = 1 THEN INSERT VALUES (1, 1) WHEN NOT MATCHED THEN INSERT VALUES (2, 2)", 10714),
        ("WHEN MATCHED THEN DELETE WHEN MATCHED THEN UPDATE SET c = 1", 5324),
        ("WHEN NOT MATCHED THEN DELETE", 10710),
        ("WHEN NOT MATCHED BY SOURCE THEN INSERT VALUES (1, 1)", 10711),
    ] {
        assert_eq!(error(&mut s, &format!("MERGE dbo.m t USING (VALUES (1)) s(i) ON s.i = t.id {clauses};")).0, number, "{clauses}");
    }
}

#[test]
fn a_missing_value_and_a_repeated_key_come_before_a_check() {
    let mut s = session("CREATE TABLE dbo.o(id int NOT NULL PRIMARY KEY, c int NOT NULL CHECK (c < 50), v varchar(4));
        INSERT dbo.o VALUES (1, 1, 'a'), (2, 2, 'b')");
    for (sql, number) in [
        ("INSERT dbo.o VALUES (1, 60, 'a')", 2627),
        ("INSERT dbo.o VALUES (3, NULL, 'abcde')", 515),
        ("INSERT dbo.o(v, c, id) VALUES ('abcde', NULL, 3)", 2628),
        ("INSERT dbo.o(c, v, id) SELECT NULL, 'abcde', 1", 515),
        ("UPDATE dbo.o SET c = NULL, v = 'abcde' WHERE id = 1", 515),
        ("UPDATE dbo.o SET c = NULL, v = 'abcde'", 2628),
        ("MERGE dbo.o t USING (VALUES (1)) s(i) ON 1 = 0 WHEN NOT MATCHED THEN INSERT VALUES (s.i, 60, 'a');", 2627),
    ] {
        assert_eq!(error(&mut s, sql).0, number, "{sql}");
    }
    let (number, message) = error(&mut s,
        "MERGE dbo.o t USING (VALUES (1)) s(i) ON t.id = s.i WHEN MATCHED THEN UPDATE SET c = 60;");
    assert_eq!(number, 547);
    assert!(message.starts_with("The MERGE statement conflicted with the CHECK constraint"), "{message}");
}

#[test]
fn a_writing_statement_shows_its_own_transaction() {
    let mut s = session("CREATE TABLE dbo.n(a int, b varbinary(8))");
    s.execute_batch("INSERT dbo.n(a) SELECT @@TRANCOUNT; BEGIN TRAN; INSERT dbo.n(a) VALUES (@@TRANCOUNT); COMMIT").unwrap();
    assert_eq!(rows(&mut s, "SELECT a FROM dbo.n"), ["2", "2"]);
    s.execute_batch("INSERT dbo.n(a) EXEC('SELECT @@TRANCOUNT')").unwrap();
    assert_eq!(rows(&mut s, "SELECT SUM(a) FROM dbo.n"), ["5"]);
    s.execute_batch("CREATE TRIGGER dbo.tn ON dbo.n AFTER DELETE AS SELECT @@TRANCOUNT, DATALENGTH(COLUMNS_UPDATED())").unwrap();
    assert_eq!(rows(&mut s, "DELETE dbo.n"), ["1 0"]);
    s.execute_batch("CREATE TABLE dbo.w(v varchar(2))").unwrap();
    assert_eq!(error(&mut s, "INSERT dbo.w EXEC('SELECT ''abc''')").0, 8152);
}

#[test]
fn a_failed_insert_uses_the_identity_values_up_to_the_failed_row() {
    let mut s = session("CREATE TABLE dbo.i(id int IDENTITY PRIMARY KEY, a int NOT NULL, t tinyint)");
    for (sql, last) in [
        ("INSERT dbo.i(a) VALUES (1), (NULL), (3)", "2"),
        ("INSERT dbo.i(a) SELECT x FROM (VALUES (1), (2), (NULL), (4)) v(x)", "5"),
        ("INSERT dbo.i(a, t) SELECT x, y FROM (VALUES (1, 1), (2, 2), (3, 999), (4, 4)) v(x, y)", "8"),
        ("INSERT dbo.i(a) VALUES (NULL)", "9"),
        ("INSERT dbo.i(a) VALUES (1), (2), (3), (4), (NULL)", "14"),
    ] {
        error(&mut s, sql);
        assert_eq!(rows(&mut s, "SELECT IDENT_CURRENT('dbo.i')"), [last], "{sql}");
    }
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM dbo.i"), ["0"]);
}

/// The server checks a row completely, with its foreign keys, before the next.
#[test]
fn the_first_row_that_fails_gives_the_error() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.fp(id int PRIMARY KEY); INSERT dbo.fp VALUES (1);
        CREATE TABLE dbo.fc(id int PRIMARY KEY, p int NULL REFERENCES dbo.fp(id), q smallint NULL, n int NOT NULL DEFAULT 1);
        INSERT dbo.fc(id, p) VALUES (5, 1), (6, 1);
        CREATE TABLE dbo.fi(id int IDENTITY(100, 1) PRIMARY KEY, p int NULL REFERENCES dbo.fp(id), u int NULL UNIQUE);
        INSERT dbo.fi(p, u) VALUES (1, 77);").unwrap();
    let mut number = |sql: &str| match s.execute_batch(sql) {
        Err(e) => e.number,
        Ok(out) => out.iter().find_map(|o| match o {
            pockettsql_types::ExecOutput::Error(e) => Some(e.number),
            pockettsql_types::ExecOutput::ResultSet(set) => set.rows[0][0].as_i64().unwrap().map(|n| i32::try_from(n).unwrap()),
            _ => None,
        }).unwrap_or(0),
    };
    for (sql, expected) in [
        ("INSERT dbo.fc(id, p) VALUES (1, 7), (5, 1)", 547),
        ("INSERT dbo.fc(id, p) VALUES (5, 1), (1, 7)", 2627),
        ("INSERT dbo.fc(id, p) VALUES (5, 7)", 2627),
        ("UPDATE dbo.fc SET id = 9, p = 7", 547),
        ("INSERT dbo.fc(id, p, q) VALUES (1, 7, 1), (2, 1, 99999)", 547),
        ("INSERT dbo.fc(id, p, q) VALUES (1, 1, 99999), (2, 7, 1)", 220),
        ("INSERT dbo.fc(id, p, n) VALUES (1, 7, 1), (2, 1, NULL)", 547),
        ("INSERT dbo.fi(p, u) VALUES (7, 1), (1, 77)", 547),
        ("SELECT CAST(IDENT_CURRENT('dbo.fi') AS int)", 101),
    ] {
        assert_eq!(number(sql), expected, "{sql}");
    }
}
