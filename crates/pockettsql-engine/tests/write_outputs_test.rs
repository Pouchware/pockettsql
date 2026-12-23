//! Statements with two OUTPUT clauses, and INSERT that reads a nested write,
//! as measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.w(id int PRIMARY KEY, c int NULL, v varchar(5) NULL);
        INSERT dbo.w VALUES (1, 1, 'a'), (2, NULL, 'x'), (3, 5, 'z');
        CREATE TABLE dbo.e(q int NULL, r varchar(20) NULL);
        CREATE TABLE dbo.d(k int IDENTITY, a int NOT NULL);").unwrap();
    s
}

/// The rows of every result, each as text.
fn results(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(set) => Some(set.rows.iter()
            .map(|r| r.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(" ")).collect()),
        ExecOutput::Error(e) => Some(vec![format!("error {}", e.number)]),
        _ => None,
    }).collect()
}

fn check(cases: &[(&str, &[&[&str]])]) {
    for (sql, expected) in cases {
        assert_eq!(results(&mut session(), sql), *expected, "{sql}");
    }
}

fn refuse(cases: &[(&str, i32)]) {
    let mut s = session();
    for (sql, number) in cases {
        let found = match s.execute_batch(sql) {
            Err(e) => e.number,
            Ok(out) => out.iter().find_map(|o| match o { ExecOutput::Error(e) => Some(e.number), _ => None }).unwrap_or(0),
        };
        assert_eq!(found, *number, "{sql}");
    }
}

#[test]
fn a_second_output_clause_goes_to_the_client() {
    check(&[
        ("UPDATE dbo.w SET c = id * 2 OUTPUT inserted.id, inserted.v INTO dbo.e OUTPUT inserted.id, deleted.c, inserted.c;
          SELECT @@ROWCOUNT; SELECT * FROM dbo.e",
            &[&["1 1 2", "2 NULL 4", "3 5 6"], &["3"], &["1 a", "2 x", "3 z"]]),
        ("DELETE dbo.w OUTPUT deleted.id INTO dbo.d(a) OUTPUT deleted.*; SELECT * FROM dbo.d",
            &[&["1 1 a", "2 NULL x", "3 5 z"], &["1 1", "2 2", "3 3"]]),
    ]);
    check(&[("MERGE dbo.w t USING (VALUES (1), (7)) s(k) ON t.id = s.k WHEN MATCHED THEN UPDATE SET c = 70
        WHEN NOT MATCHED THEN INSERT(id) VALUES (s.k) OUTPUT inserted.id, $action INTO dbo.e OUTPUT $action, s.k; SELECT * FROM dbo.e",
        &[&["UPDATE 1", "INSERT 7"], &["1 UPDATE", "7 INSERT"]])]);
    // An error in the target undoes the write.
    let mut s = session();
    assert_eq!(s.execute_batch("DELETE dbo.w OUTPUT deleted.c INTO dbo.d(a) OUTPUT deleted.id").unwrap_err().number, 515);
    assert_eq!(results(&mut s, "SELECT COUNT(*) FROM dbo.w; SELECT COUNT(*) FROM dbo.d"), [["3"], ["0"]]);
}

#[test]
fn an_insert_reads_the_rows_of_a_nested_write() {
    check(&[
        ("INSERT dbo.e SELECT a, b FROM (UPDATE dbo.w SET c = c + 1 OUTPUT inserted.c, deleted.v) x(a, b) WHERE a > 2;
          SELECT @@ROWCOUNT; SELECT * FROM dbo.e; SELECT c FROM dbo.w",
            &[&["1"], &["6 z"], &["2", "NULL", "6"]]),
        ("INSERT dbo.e(q, r) SELECT id, act FROM (MERGE dbo.w t USING (VALUES (1), (7)) s(k) ON t.id = s.k
          WHEN MATCHED THEN UPDATE SET c = 70 WHEN NOT MATCHED THEN INSERT(id) VALUES (s.k)
          OUTPUT inserted.id, $action AS act) m WHERE act = 'UPDATE'; SELECT * FROM dbo.e", &[&["1 UPDATE"]]),
        ("WITH k AS (SELECT * FROM dbo.w WHERE id > 1) INSERT dbo.e(q) OUTPUT inserted.q SELECT id * 2 FROM (DELETE k OUTPUT deleted.id) x;
          SELECT id FROM dbo.w", &[&["4", "6"], &["1"]]),
        ("INSERT dbo.w(id) SELECT id FROM (DELETE dbo.w OUTPUT deleted.id) x; SELECT * FROM dbo.w",
            &[&["1 NULL NULL", "2 NULL NULL", "3 NULL NULL"]]),
    ]);
    // An error in either write undoes both.
    let mut s = session();
    assert_eq!(s.execute_batch("INSERT dbo.d(a) SELECT c FROM (DELETE dbo.w OUTPUT deleted.c) x").unwrap_err().number, 515);
    assert_eq!(results(&mut s, "SELECT COUNT(*) FROM dbo.w; SELECT COUNT(*) FROM dbo.d"), [["3"], ["0"]]);
    // The nested write can have a trigger, but the INSERT cannot.
    s.execute_batch("CREATE TRIGGER dbo.wt ON dbo.w AFTER DELETE, INSERT AS SET NOCOUNT ON").unwrap();
    assert_eq!(results(&mut s, "INSERT dbo.e(q) SELECT id FROM (DELETE dbo.w OUTPUT deleted.id) x; SELECT q FROM dbo.e"), [["1", "2", "3"]]);
    assert_eq!(s.execute_batch("INSERT dbo.w(id) SELECT q FROM (DELETE dbo.e OUTPUT deleted.q) x").unwrap_err().number, 355);
    assert_eq!(s.execute_batch("DELETE dbo.w OUTPUT deleted.id INTO dbo.d(a) OUTPUT deleted.id").unwrap_err().number, 334);
}

#[test]
fn a_nested_write_has_limits() {
    const D: &str = "(DELETE dbo.w OUTPUT deleted.id) x";
    let cases: Vec<(String, i32)> = [
        ("INSERT dbo.e(q) OUTPUT inserted.q INTO dbo.d(a) SELECT id FROM @", 10717), ("INSERT dbo.e(q) SELECT TOP 1 id FROM @", 10717),
        ("INSERT dbo.e(q) SELECT id FROM @ ORDER BY id", 10717), ("INSERT dbo.e(q) SELECT id FROM @ GROUP BY id", 10717),
        ("INSERT dbo.e(q) SELECT DISTINCT id FROM @", 10722), ("INSERT dbo.e(q) SELECT COUNT(*) FROM @", 5322),
        ("INSERT dbo.e(q) SELECT id FROM @ WHERE id IN (SELECT 1)", 5323),
        ("INSERT dbo.e(q) SELECT ROW_NUMBER() OVER (ORDER BY id) FROM @", 5329),
        ("INSERT dbo.e(q) SELECT x.id FROM @ JOIN dbo.e e ON e.q = x.id", 10727), ("INSERT dbo.e(q) SELECT id FROM @ UNION ALL SELECT 9", 10732),
        ("SELECT * FROM @", 10729), ("SELECT id INTO #z FROM @", 10729), ("INSERT dbo.e(q) SELECT id FROM (SELECT id FROM @) y", 10729),
        ("INSERT dbo.e(q) SELECT id FROM (DELETE dbo.w) x", 10716),
        ("INSERT dbo.e(q) SELECT id FROM (DELETE dbo.w OUTPUT deleted.id INTO dbo.d(a) OUTPUT deleted.id) x", 10720),
        ("INSERT dbo.e(q) SELECT a FROM (DELETE dbo.w OUTPUT deleted.id + 1) x", 8155),
        ("INSERT dbo.e(q) SELECT id FROM (DELETE dbo.w OUTPUT deleted.id, deleted.id) x", 8156),
        ("INSERT dbo.e SELECT * FROM (DELETE dbo.w OUTPUT deleted.id) x(a, b)", 8159),
    ].into_iter().map(|(sql, number)| (sql.replace('@', D), number)).collect();
    refuse(&cases.iter().map(|(sql, number)| (sql.as_str(), *number)).collect::<Vec<_>>());
    assert_eq!(results(&mut session(), "SELECT COUNT(*) FROM dbo.w"), [["3"]]);
}

#[test]
fn an_output_list_names_the_table_of_each_column() {
    refuse(&[
        ("DELETE dbo.w OUTPUT id", 207), ("INSERT dbo.e OUTPUT q VALUES (1, 'a')", 207),
        ("DELETE a OUTPUT q FROM dbo.w a JOIN dbo.e b ON b.q = a.id", 207), ("DELETE dbo.w OUTPUT (SELECT 1)", 10705),
        ("DELETE dbo.w OUTPUT *", 102), ("SELECT 1; DELETE dbo.w OUTPUT deleted.nope", 207),
    ]);
}
