//! Triggers of tables that a foreign key changes, measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

const TABLES: &str = "CREATE TABLE dbo.a(id int NOT NULL PRIMARY KEY, c int);
CREATE TABLE dbo.b(id int NOT NULL PRIMARY KEY, p int REFERENCES dbo.a(id) ON DELETE CASCADE ON UPDATE CASCADE);
CREATE TABLE dbo.c(id int NOT NULL PRIMARY KEY, p int REFERENCES dbo.b(id) ON DELETE CASCADE);
CREATE TABLE dbo.d(id int NOT NULL PRIMARY KEY, p int REFERENCES dbo.a(id) ON DELETE SET NULL ON UPDATE SET NULL);
CREATE TABLE dbo.l(n int IDENTITY, e varchar(9), i int, d int, r int, u int);
INSERT dbo.a VALUES (1, 0), (2, 0), (3, 0); INSERT dbo.b VALUES (10, 1), (11, 1), (12, 2); INSERT dbo.c VALUES (20, 10), (21, 12);
INSERT dbo.d VALUES (30, 1), (31, 2);";

fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch(TABLES).unwrap();
    for (table, column) in [("a", "c"), ("b", "p"), ("c", "p"), ("d", "p")] {
        s.execute_batch(&format!(
            "CREATE TRIGGER dbo.t{table} ON dbo.{table} AFTER UPDATE, DELETE AS INSERT dbo.l(e, i, d, r, u)
             SELECT '{table}', (SELECT SUM(id) FROM inserted), (SELECT SUM(id) FROM deleted), @@ROWCOUNT,
                CASE WHEN UPDATE({column}) AND EXISTS (SELECT 1 FROM inserted) THEN 1 ELSE 0 END")).unwrap();
    }
    s
}

fn log(s: &mut Session) -> Vec<String> {
    let out = s.execute_batch("SELECT CONCAT(e, ' ', i, '/', d, ' ', r, ' ', u) FROM dbo.l ORDER BY n; DELETE dbo.l").unwrap();
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!() };
    set.rows.iter().map(|r| r[0].to_display_string()).collect()
}

#[test]
fn cascades_fire_the_triggers_of_the_changed_tables() {
    let mut s = session();
    s.execute_batch("DELETE dbo.a WHERE id = 1").unwrap();
    assert_eq!(log(&mut s), ["d 30/30 1 1", "c /20 1 0", "b /21 2 0", "a /1 1 0"]);
    s.execute_batch("UPDATE dbo.a SET id = 5 WHERE id = 2").unwrap();
    assert_eq!(log(&mut s), ["d 31/31 1 1", "b 12/12 1 1", "a 5/2 1 0"]);
    // No row of another table changes.
    s.execute_batch("DELETE dbo.a WHERE id = 3").unwrap();
    assert_eq!(log(&mut s), ["a /3 1 0"]);
    s.execute_batch("MERGE dbo.a AS t USING (VALUES (5)) s(id) ON s.id = t.id WHEN MATCHED THEN DELETE;").unwrap();
    assert_eq!(log(&mut s), ["c /21 1 0", "b /12 1 0", "a /5 1 0"]);
}

#[test]
fn a_cascaded_trigger_needs_no_trigger_on_the_first_table() {
    let mut s = session();
    s.execute_batch("DROP TRIGGER dbo.ta; DISABLE TRIGGER dbo.tc ON dbo.c").unwrap();
    s.execute_batch("DECLARE @i int = 1; DELETE dbo.a WHERE id = @i").unwrap();
    assert_eq!(log(&mut s), ["d 30/30 1 1", "b /21 2 0"]);
    // A trigger that rolls back takes the whole statement with it.
    s.execute_batch("ALTER TRIGGER dbo.tb ON dbo.b AFTER DELETE AS ROLLBACK").unwrap();
    assert_eq!(s.execute_batch("DELETE dbo.a WHERE id = 2").unwrap_err().number, 3609);
    let out = s.execute_batch("SELECT (SELECT COUNT(*) FROM dbo.a) + (SELECT COUNT(*) FROM dbo.b) + (SELECT COUNT(p) FROM dbo.d)").unwrap();
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!() };
    assert_eq!(set.rows[0][0].as_i64().unwrap(), Some(4));
}
