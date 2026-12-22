//! When a transaction takes the only writer of a database file.
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn on_disk(name: &str) -> (Directory, Arc<Engine>) {
    let dir = std::env::temp_dir().join(format!("pt-writer-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = Engine::new(Instance::open_dir(&dir).unwrap());
    (Directory(dir), engine)
}

fn values(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_batch(sql).unwrap();
    let sets = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    sets.flatten().map(|row| SqlValue::to_display_string(&row[0])).collect()
}

const SETUP: &[&str] = &[
    "CREATE TABLE dbo.a(id int PRIMARY KEY, v int); CREATE TABLE dbo.b(id int PRIMARY KEY, v int);
     INSERT dbo.a VALUES (1, 1), (2, 2); INSERT dbo.b VALUES (1, 1), (2, 2)",
    "CREATE PROCEDURE dbo.reads AS SELECT v FROM dbo.a WHERE id = 1",
    "CREATE PROCEDURE dbo.writes AS UPDATE dbo.a SET v = v + 1 WHERE id = 1",
];

/// What the first session does before it starts the transaction, and in it.
const READS: &[(&str, &str)] = &[
    ("", "SELECT v FROM dbo.a WHERE id = 1"),
    ("", "EXEC dbo.reads"),
    ("", "EXEC('SELECT v FROM dbo.a')"),
    ("", "EXEC sp_executesql N'SELECT v FROM dbo.a'"),
    ("", "DECLARE c CURSOR LOCAL FOR SELECT v FROM dbo.a; OPEN c; FETCH c; CLOSE c"),
    ("", "DECLARE c CURSOR LOCAL STATIC FOR SELECT v FROM dbo.a; OPEN c; FETCH c; CLOSE c"),
    ("", "DECLARE @t TABLE(v int, w AS v * 2); INSERT @t SELECT v FROM dbo.a"),
    ("CREATE TABLE #t(v int)", "INSERT #t VALUES (1), (2)"),
    ("CREATE TABLE #t(v int)", "INSERT #t SELECT v FROM dbo.a"),
    ("CREATE TABLE #t(v int)", "INSERT #t EXEC dbo.reads; INSERT #t VALUES (3)"),
    ("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ", "SELECT v FROM dbo.a"),
    ("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE", "SELECT v FROM dbo.a"),
];

/// A transaction that only reads does not stop another writer, and can still
/// write after that one is done.
#[test]
fn reading_leaves_the_writer_free() {
    let (_dir, engine) = on_disk("reads");
    let mut setup = engine.open_session("master", "sa").unwrap();
    for sql in SETUP {
        setup.execute_batch(sql).unwrap();
    }
    let mut wrong = Vec::new();
    for (before, read) in READS {
        let mut reader = engine.open_session("master", "sa").unwrap();
        let mut writer = engine.open_session("master", "sa").unwrap();
        reader.execute_batch(before).unwrap();
        reader.execute_batch("SET LOCK_TIMEOUT 300; BEGIN TRAN").unwrap();
        reader.execute_batch(read).unwrap();
        if let Err(error) = writer.execute_batch("SET LOCK_TIMEOUT 300; UPDATE dbo.b SET v = v + 1 WHERE id = 1") {
            wrong.push(format!("{read}: the writer got {error}"));
        }
        for write in ["UPDATE dbo.b SET v = v + 1 WHERE id = 2", "EXEC dbo.writes"] {
            if let Err(error) = reader.execute_batch(write) {
                wrong.push(format!("{read}: {write} got {error}"));
            }
        }
        if before.contains("#t") {
            let count = "SELECT COUNT(*) FROM #t";
            if values(&mut reader, count) != ["2"] {
                wrong.push(format!("{read}: the temporary table lost rows"));
            }
            reader.execute_batch("ROLLBACK").unwrap();
            if values(&mut reader, count) != ["0"] {
                wrong.push(format!("{read}: the temporary table kept rows"));
            }
        } else {
            reader.execute_batch("COMMIT").unwrap();
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let commits = READS.iter().filter(|(before, _)| !before.contains("#t")).count();
    assert_eq!(values(&mut setup, "SELECT v FROM dbo.b ORDER BY id"), [(READS.len() + 1).to_string(), (commits + 2).to_string()]);
}

/// Temporary tables made, changed and dropped inside a transaction.
#[test]
fn temporary_tables_leave_the_writer_free() {
    let memory = Engine::new(Instance::in_memory().unwrap());
    let (_dir, disk) = on_disk("temporary");
    let steps = [
        ("", "CREATE TABLE #n(v int); INSERT #n VALUES (1), (2)", "2", None),
        ("", "SELECT v INTO #n FROM dbo.a", "2", None),
        ("", "SELECT v INTO #n FROM dbo.a; CREATE INDEX i ON #n(v); ALTER TABLE #n ADD w int; UPDATE #n SET w = v", "2", None),
        ("", "CREATE TABLE #n(v int IDENTITY PRIMARY KEY, x int); INSERT #n(x) SELECT v FROM dbo.a; SAVE TRAN s; INSERT #n(x) VALUES (9); ROLLBACK TRAN s", "2", None),
        ("CREATE TABLE #n(v int); INSERT #n VALUES (7)", "TRUNCATE TABLE #n; INSERT #n VALUES (1), (2)", "2", Some("1")),
        ("CREATE TABLE #n(v int); INSERT #n VALUES (7)", "DROP TABLE #n; SELECT v INTO #n FROM dbo.a", "2", Some("1")),
    ];
    let mut wrong = Vec::new();
    for (kind, engine) in [("memory", &memory), ("disk", &disk)] {
        let mut setup = engine.open_session("master", "sa").unwrap();
        for sql in SETUP {
            setup.execute_batch(sql).unwrap();
        }
        for (before, step, inside, after) in steps {
            let mut session = engine.open_session("master", "sa").unwrap();
            let mut writer = engine.open_session("master", "sa").unwrap();
            session.execute_batch(before).unwrap();
            session.execute_batch("SET LOCK_TIMEOUT 300; BEGIN TRAN").unwrap();
            session.execute_batch(step).unwrap_or_else(|e| panic!("{kind} {step}: {e}"));
            let blocked = writer.execute_batch("SET LOCK_TIMEOUT 300; UPDATE dbo.b SET v = v + 1 WHERE id = 1").is_err();
            if blocked {
                wrong.push(format!("{kind} {step}: the writer waited"));
            }
            if let Err(error) = session.execute_batch("UPDATE dbo.b SET v = v + 1 WHERE id = 2") {
                wrong.push(format!("{kind} {step}: the write got {error}"));
            }
            let count = "SELECT COUNT(*) FROM #n";
            if values(&mut session, count) != [inside] {
                wrong.push(format!("{kind} {step}: rows inside"));
            }
            session.execute_batch("ROLLBACK").unwrap();
            let left = session.execute_batch(count).ok().map(|_| values(&mut session, count));
            if left != after.map(|n| vec![n.to_owned()]) {
                wrong.push(format!("{kind} {step}: after the rollback {left:?}"));
            }
        }
        assert_eq!(values(&mut setup, "SELECT v FROM dbo.b WHERE id = 2"), ["2"]);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A transaction that begins again as the writer goes back to its savepoints
/// as before.
#[test]
fn savepoints_survive_a_new_start_as_the_writer() {
    let memory = Engine::new(Instance::in_memory().unwrap());
    let (_dir, disk) = on_disk("savepoints");
    for engine in [&memory, &disk] {
        let mut session = engine.open_session("master", "sa").unwrap();
        let mut writer = engine.open_session("master", "sa").unwrap();
        for sql in SETUP {
            session.execute_batch(sql).unwrap();
        }
        session.execute_batch(
            "CREATE TABLE #n(v int); SET LOCK_TIMEOUT 2000; BEGIN TRAN; INSERT #n SELECT v FROM dbo.a WHERE id = 1;
             SAVE TRAN one; INSERT #n VALUES (20); CREATE TABLE #late(x int); INSERT #late VALUES (5);
             SAVE TRAN two; DELETE #n; DROP TABLE #late; INSERT #n SELECT v + 100 FROM dbo.a").unwrap();
        writer.execute_batch("SET LOCK_TIMEOUT 2000; UPDATE dbo.b SET v = 70 WHERE id = 1").unwrap();
        session.execute_batch("UPDATE dbo.b SET v = v + 1 WHERE id = 2").unwrap();
        let all = "SELECT v FROM #n ORDER BY v";
        assert_eq!(values(&mut session, all), ["101", "102"]);
        assert!(session.execute_batch("SELECT x FROM #late").is_err());
        session.execute_batch("ROLLBACK TRAN two").unwrap();
        assert_eq!(values(&mut session, all), ["1", "20"]);
        assert_eq!(values(&mut session, "SELECT x FROM #late"), ["5"]);
        assert_eq!(values(&mut session, "SELECT v FROM dbo.b ORDER BY id"), ["70", "2"]);
        session.execute_batch("UPDATE dbo.b SET v = v + 5 WHERE id = 2; ROLLBACK TRAN one").unwrap();
        assert_eq!(values(&mut session, all), ["1"]);
        session.execute_batch("COMMIT").unwrap();
        assert_eq!(values(&mut session, "SELECT v FROM #n UNION ALL SELECT v FROM dbo.b"), ["1", "70", "2"]);
    }
}

/// Writes of an open transaction are in the way of another writer only as
/// long as that one wants to wait.
#[test]
fn a_blocked_autocommit_write_obeys_its_timeout() {
    let (_dir, engine) = on_disk("timeout");
    let mut owner = engine.open_session("master", "sa").unwrap();
    for sql in SETUP {
        owner.execute_batch(sql).unwrap();
    }
    owner.execute_batch("BEGIN TRAN; UPDATE dbo.a SET v = 7 WHERE id = 1; SELECT SUM(v) FROM dbo.a").unwrap();
    let mut other = engine.open_session("master", "sa").unwrap();
    let start = Instant::now();
    let error = other.execute_batch("SET LOCK_TIMEOUT 200; UPDATE dbo.b SET v = 7 WHERE id = 1").unwrap_err();
    assert_eq!(error.number, 1222);
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    std::thread::scope(|scope| {
        let waits = scope.spawn(move || other.execute_batch("SET LOCK_TIMEOUT -1; UPDATE dbo.b SET v = 7 WHERE id = 1"));
        std::thread::sleep(Duration::from_millis(400));
        owner.execute_batch("COMMIT").unwrap();
        waits.join().unwrap().unwrap();
    });
}

#[test]
fn a_table_variable_with_a_computed_column_survives_a_rollback() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let sql = "DECLARE @t TABLE(id int IDENTITY PRIMARY KEY, a int, b AS a * 2); BEGIN TRAN; INSERT @t(a) VALUES (4), (5); ROLLBACK; SELECT SUM(b) FROM @t";
    assert_eq!(values(&mut session, sql), ["18"]);
}

/// A transaction keeps its first writes until something needs them.
#[test]
fn every_read_sees_the_earlier_writes_of_its_transaction() {
    let (_dir, engine) = on_disk("own");
    let mut session = engine.open_session("master", "sa").unwrap();
    for sql in SETUP {
        session.execute_batch(sql).unwrap();
    }
    session.execute_batch("CREATE FUNCTION dbo.f() RETURNS int AS BEGIN RETURN (SELECT v FROM dbo.a WHERE id = 1) END").unwrap();
    session.execute_batch("CREATE TABLE #t(v int)").unwrap();
    for read in [
        "SELECT v FROM dbo.a WHERE id = 1",
        "EXEC dbo.reads",
        "EXEC('SELECT v FROM dbo.a WHERE id = 1')",
        "EXEC sp_executesql N'SELECT v FROM dbo.a WHERE id = @id', N'@id int', 1",
        "DECLARE c CURSOR LOCAL FOR SELECT v FROM dbo.a WHERE id = 1; OPEN c; FETCH c",
        "DECLARE @v int; DECLARE c CURSOR LOCAL FOR SELECT v FROM dbo.a WHERE id = 1; OPEN c; FETCH c INTO @v; SELECT @v",
        "DECLARE @c CURSOR; SET @c = CURSOR FOR SELECT v FROM dbo.a WHERE id = 1; OPEN @c; FETCH @c",
        "DECLARE @v int = (SELECT v FROM dbo.a WHERE id = 1); SELECT @v",
        "DECLARE @v int; SET @v = (SELECT v FROM dbo.a WHERE id = 1); SELECT @v",
        "DECLARE @v int; SELECT @v = v FROM dbo.a WHERE id = 1; SELECT @v",
        "SELECT dbo.f()",
        "DECLARE @v int = dbo.f(); SELECT @v",
        "DECLARE @v int; SET @v = 1 + dbo.f() - 1; SELECT @v",
        "IF dbo.f() = 70 SELECT 70",
        "WHILE (SELECT v FROM dbo.a WHERE id = 1) < 73 UPDATE dbo.a SET v = v + 1 WHERE id = 1; SELECT v - 3 FROM dbo.a WHERE id = 1",
        "DECLARE @v int; SELECT @v = dbo.f(); SELECT @v",
        "UPDATE dbo.b SET v = (SELECT v FROM dbo.a WHERE id = 1) WHERE id = 1; SELECT v FROM dbo.b WHERE id = 1",
        "UPDATE dbo.b SET v = dbo.f() WHERE id = 1; SELECT v FROM dbo.b WHERE id = 1",
        "INSERT dbo.b SELECT 3, v FROM dbo.a WHERE v = 70; SELECT v FROM dbo.b WHERE id = 3",
        "DELETE dbo.b WHERE id = (SELECT v - 69 FROM dbo.a WHERE id = 1); SELECT 69 + COUNT(*) FROM dbo.b",
        "UPDATE dbo.a SET v = v + 1 WHERE v = 70; IF @@ROWCOUNT = 1 SELECT 70",
        "DECLARE @v int; EXEC @v = dbo.f; SELECT @v",
        "IF EXISTS (SELECT 1 FROM dbo.a WHERE v = 70) SELECT 70",
        "DECLARE @t TABLE(v int); INSERT @t SELECT v FROM dbo.a WHERE id = 1; SELECT v FROM @t",
        "INSERT #t SELECT v FROM dbo.a WHERE id = 1; SELECT v FROM #t",
        "INSERT #t EXEC dbo.reads; SELECT v FROM #t",
        "SELECT v INTO #u FROM dbo.a WHERE id = 1; SELECT v FROM #u",
    ] {
        session.execute_batch("BEGIN TRAN; UPDATE dbo.a SET v = 70 WHERE id = 1").unwrap();
        assert_eq!(values(&mut session, read), ["70"], "{read}");
        session.execute_batch("ROLLBACK").unwrap();
    }
}
