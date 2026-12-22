//! What a session can do while another one holds locks.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlError, SqlValue};

const PROBES: &[&str] = &[
    "SELECT v FROM dbo.lt WHERE id = 1",
    "SELECT v FROM dbo.lt WHERE id = 3",
    "SELECT COUNT(*) FROM dbo.lt",
    "SELECT COUNT(*) FROM dbo.lt WITH (READPAST)",
    "UPDATE dbo.lt SET v = 9 WHERE id = 1",
    "UPDATE dbo.lt SET v = 9 WHERE id = 3",
    "INSERT dbo.lt VALUES (99, 9)",
    "SELECT id FROM dbo.lt WITH (UPDLOCK) WHERE id = 1",
    "SELECT id FROM dbo.lt WITH (UPDLOCK) WHERE id = 3",
    "SELECT TOP (1) id FROM dbo.lt WITH (UPDLOCK, READPAST, ROWLOCK) ORDER BY id",
    "SELECT TOP (1) q.id FROM dbo.lt q WITH (UPDLOCK, READPAST, ROWLOCK) WHERE q.v < 50 ORDER BY q.id",
    "SELECT TOP 0 1 FROM dbo.lt WITH (TABLOCKX)",
    "SELECT TOP 0 1 FROM dbo.lt WITH (TABLOCK)",
    "SELECT id FROM dbo.lt WITH (HOLDLOCK) WHERE id = 1",
];

/// Statements that hold locks, and what each probe does then: the rows that it
/// reads, `.` for none and `!` for a wait. Measured on SQL Server 2022. The
/// commands left out differ, see docs/correctness.md.
const HOLDERS: &[(&str, &str)] = &[
    ("SELECT TOP 0 1 FROM dbo.lt WITH (TABLOCKX)", "! ! ! ! ! ! ! ! ! ! ! ! ! !"),
    ("SELECT TOP 0 1 FROM dbo.lt WITH (TABLOCK)", "1 3 3 3 . . . 1 3 1 1 . . 1"),
    ("SELECT TOP 0 1 FROM dbo.lt WITH (TABLOCK, HOLDLOCK)", "1 3 3 3 ! ! ! ! ! ! ! ! . 1"),
    ("SELECT TOP 0 1 FROM dbo.lt WITH (TABLOCK, XLOCK)", "1 3 3 3 . . . 1 3 1 1 . . 1"),
    ("SELECT TOP 0 1 FROM dbo.lt WITH (TABLOCK, UPDLOCK)", "1 3 3 3 . . . 1 3 1 1 . . 1"),
    ("SELECT id FROM dbo.lt WITH (TABLOCKX) WHERE id = 1", "! ! ! ! ! ! ! ! ! ! ! ! ! !"),
    ("DECLARE @x int; SELECT @x = COUNT(*) FROM dbo.lt WITH (TABLOCKX)", "! ! ! ! ! ! ! ! ! ! ! ! ! !"),
    ("DECLARE @x int; SELECT @x = v FROM dbo.lt WITH (UPDLOCK) WHERE id = 1", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("DECLARE @x int = (SELECT v FROM dbo.lt WITH (UPDLOCK) WHERE id = 1)", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("SELECT id FROM dbo.lt WITH (UPDLOCK) WHERE id = 1", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("SELECT q.id FROM dbo.lt AS q WITH (UPDLOCK, ROWLOCK) WHERE q.id = 1", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("SELECT TOP (1) q.id FROM dbo.lt q WITH (UPDLOCK, READPAST, ROWLOCK) ORDER BY q.id", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("SELECT TOP (1) id FROM dbo.lt WITH (UPDLOCK) ORDER BY id DESC", "1 3 3 3 . ! . 1 ! 1 1 ! ! 1"),
    ("SELECT id FROM dbo.lt WITH (XLOCK, ROWLOCK) WHERE id = 1", "! 3 ! 2 ! . . ! 3 2 2 ! ! !"),
    ("SELECT id FROM dbo.lt WITH (HOLDLOCK) WHERE id = 1", "1 3 3 3 ! . . 1 3 1 1 ! . 1"),
    ("SELECT id FROM dbo.lt WITH (REPEATABLEREAD) WHERE id = 1", "1 3 3 3 ! . . 1 3 1 1 ! . 1"),
    ("SELECT id FROM dbo.lt WITH (HOLDLOCK) WHERE id = 99", "1 3 3 3 . . ! 1 3 1 1 ! . 1"),
    ("SELECT id FROM dbo.lt WITH (UPDLOCK, HOLDLOCK) WHERE id = 99", "1 3 3 3 . . ! 1 3 1 1 ! ! 1"),
    ("SELECT a.id FROM dbo.lt a WITH (UPDLOCK) JOIN dbo.lt2 b ON a.id = b.id WHERE a.id = 1", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("WITH c AS (SELECT id FROM dbo.lt WITH (UPDLOCK) WHERE id = 1) SELECT * FROM c", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("SELECT * FROM (SELECT id FROM dbo.lt WITH (UPDLOCK) WHERE id = 1) d", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("SELECT 1 WHERE EXISTS (SELECT 1 FROM dbo.lt WITH (UPDLOCK) WHERE id = 1)", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("IF EXISTS (SELECT 1 FROM dbo.lt WITH (UPDLOCK, HOLDLOCK) WHERE id = 1) SELECT 1", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("UPDATE dbo.lt SET v = 0 WHERE id = 1", "! 3 ! 2 ! . . ! 3 2 2 ! ! !"),
    ("UPDATE q SET v = 0 FROM dbo.lt q WHERE q.id = 1", "! 3 ! 2 ! . . ! 3 2 2 ! ! !"),
    ("UPDATE dbo.lt WITH (TABLOCKX) SET v = 0 WHERE id = 1", "! ! ! ! ! ! ! ! ! ! ! ! ! !"),
    ("UPDATE dbo.lt SET v = 0 WHERE id = 99", "1 3 3 3 . . . 1 3 1 1 ! ! 1"),
    ("SELECT id FROM dbo.lt WHERE id = 1", "1 3 3 3 . . . 1 3 1 1 . . 1"),
    ("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; SELECT id FROM dbo.lt WHERE id = 1", "1 3 3 3 ! . . 1 3 1 1 ! . 1"),
    ("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; SELECT id FROM dbo.lt WHERE id > 2", "1 3 3 3 . ! ! 1 3 1 1 ! . 1"),
    ("SELECT id FROM dbo.lt WITH (TABLOCK) WHERE id = 1", "1 3 3 3 . . . 1 3 1 1 . . 1"),
    ("SELECT id FROM dbo.lt WITH (TABLOCK, HOLDLOCK) WHERE id = 1", "1 3 3 3 ! ! ! ! ! ! ! ! . 1"),
    ("SELECT id FROM dbo.lt WITH (TABLOCK, XLOCK) WHERE id = 1", "! ! ! ! ! ! ! ! ! ! ! ! ! !"),
    ("SELECT id FROM dbo.lt WITH (TABLOCK, UPDLOCK) WHERE id = 1", "! ! ! ! ! ! ! ! ! ! ! ! ! !"),
    ("SELECT id FROM dbo.lt WITH (TABLOCKX, HOLDLOCK) WHERE id = 99", "! ! ! ! ! ! ! ! ! ! ! ! ! !"),
    ("SELECT id FROM dbo.lt WITH (UPDLOCK) WHERE id = 99", "1 3 3 3 . . . 1 3 1 1 ! ! 1"),
    ("SELECT id FROM dbo.lt WITH (UPDLOCK)", "1 3 3 3 ! ! . ! ! . . ! ! 1"),
    ("SELECT id FROM dbo.lt WITH (UPDLOCK) WHERE v = 1", "1 3 3 3 ! . . ! 3 2 2 ! ! 1"),
    ("SELECT id FROM dbo.lt WITH (XLOCK) WHERE v = 1", "! 3 ! 2 ! . . ! 3 2 2 ! ! !"),
    ("SELECT id FROM dbo.lt WITH (HOLDLOCK) WHERE v = 1", "1 3 3 3 ! ! ! 1 3 1 1 ! . 1"),
    ("SELECT id FROM dbo.lt WITH (HOLDLOCK)", "1 3 3 3 ! ! ! 1 3 1 1 ! . 1"),
    ("SELECT id FROM dbo.lt WITH (REPEATABLEREAD) WHERE v = 1", "1 3 3 3 ! . . 1 3 1 1 ! . 1"),
    ("SELECT TOP 0 id FROM dbo.lt WITH (UPDLOCK)", "1 3 3 3 . . . 1 3 1 1 ! ! 1"),
    ("SELECT id FROM dbo.lt WITH (UPDLOCK) WHERE id = 1 UNION ALL SELECT id FROM dbo.lt WITH (UPDLOCK) WHERE id = 2", "1 3 3 3 ! . . ! 3 3 3 ! ! 1"),
    ("UPDATE dbo.lt SET v = 0 WHERE v = 1", "! 3 ! 2 ! . . ! 3 2 2 ! ! !"),
];

fn rows(out: &[ExecOutput]) -> Vec<String> {
    let rows = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    rows.flatten().map(|row| SqlValue::to_display_string(&row[0])).collect()
}

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn on_disk(name: &str) -> (Directory, Arc<Engine>) {
    let dir = std::env::temp_dir().join(format!("pt-locks-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = Engine::new(Instance::open_dir(&dir).unwrap());
    (Directory(dir), engine)
}

#[test]
fn hints_block_what_they_block_on_the_server() {
    let (_dir, engine) = on_disk("matrix");
    let mut setup = engine.open_session("master", "sa").unwrap();
    setup.execute_batch("CREATE TABLE dbo.lt(id int PRIMARY KEY, v int); CREATE TABLE dbo.lt2(id int PRIMARY KEY); INSERT dbo.lt2 VALUES (1)").unwrap();
    let mut wrong = Vec::new();
    for (holder, expected) in HOLDERS {
        let mut found = Vec::new();
        setup.execute_batch("DELETE dbo.lt; INSERT dbo.lt VALUES (1,1),(2,2),(3,3)").unwrap();
        for probe in PROBES {
            let mut owner = engine.open_session("master", "sa").unwrap();
            let mut other = engine.open_session("master", "sa").unwrap();
            owner.execute_batch("BEGIN TRAN").unwrap();
            owner.execute_batch(holder).unwrap();
            other.execute_batch("SET LOCK_TIMEOUT 0; BEGIN TRAN").unwrap();
            found.push(match other.execute_batch(probe) {
                Ok(out) => Some(rows(&out).join(",")).filter(|r| !r.is_empty()).unwrap_or_else(|| ".".into()),
                Err(error) if error.number == 1222 => "!".into(),
                Err(error) => error.to_string(),
            });
            // Closing a session rolls its transaction back.
        }
        // SQLite has one writer, so another one waits also for other rows.
        let writes = holder.starts_with("UPDATE");
        for ((probe, found), expected) in PROBES.iter().zip(&found).zip(expected.split(' ')) {
            let limited = writes && (probe.starts_with("UPDATE") || probe.starts_with("INSERT")) && found == "!";
            if found != expected && !limited {
                wrong.push(format!("{holder} | {probe}: {found} instead of {expected}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Several workers empty a queue. Return the jobs in the order of the workers.
fn work(engine: &Arc<Engine>, take: &str) -> Vec<String> {
    let mut setup = engine.open_session("master", "sa").unwrap();
    setup.execute_batch("DROP TABLE IF EXISTS dbo.jobs; CREATE TABLE dbo.jobs(id int PRIMARY KEY, done int NOT NULL)").unwrap();
    let values: Vec<_> = (1..=60).map(|id| format!("({id},0)")).collect();
    setup.execute_batch(&format!("INSERT dbo.jobs VALUES {}", values.join(","))).unwrap();
    let done = Mutex::new(Vec::new());
    let left = AtomicUsize::new(60);
    let start = Instant::now();
    std::thread::scope(|scope| for _ in 0..4 {
        scope.spawn(|| {
            let mut session = engine.open_session("master", "sa").unwrap();
            while left.load(Ordering::Acquire) > 0 && start.elapsed() < Duration::from_secs(60) {
                let step = |s: &mut pockettsql_engine::Session| -> Result<Vec<String>, SqlError> {
                    s.execute_batch("BEGIN TRAN")?;
                    let job = rows(&s.execute_batch(take)?);
                    s.execute_batch("COMMIT")?;
                    Ok(job)
                };
                match step(&mut session) {
                    Ok(jobs) => {
                        left.fetch_sub(jobs.len(), Ordering::AcqRel);
                        done.lock().unwrap().extend(jobs);
                    }
                    Err(error) => panic!("{error} in {take}"),
                }
            }
        });
    });
    done.into_inner().unwrap()
}

#[test]
fn workers_take_every_job_of_a_queue_once() {
    let memory = Engine::new(Instance::in_memory().unwrap());
    let (_dir, disk) = on_disk("queue");
    for engine in [&memory, &disk] {
        for take in [
            "DECLARE @id int; SELECT TOP (1) @id = id FROM dbo.jobs WITH (UPDLOCK, READPAST, ROWLOCK) WHERE done = 0 ORDER BY id;
             UPDATE dbo.jobs SET done = 1 WHERE id = @id; SELECT @id WHERE @id IS NOT NULL",
            "WITH next AS (SELECT TOP (1) * FROM dbo.jobs WITH (UPDLOCK, READPAST, ROWLOCK) WHERE done = 0 ORDER BY id)
             UPDATE next SET done = 1 OUTPUT inserted.id",
            "DELETE TOP (1) FROM dbo.jobs WITH (READPAST, ROWLOCK) OUTPUT deleted.id",
            "UPDATE TOP (1) dbo.jobs WITH (READPAST) SET done = 1 OUTPUT inserted.id WHERE done = 0",
        ] {
            let done = work(engine, take);
            assert_eq!(done.iter().collect::<BTreeSet<_>>().len(), 60, "{take}");
            assert_eq!(done.len(), 60, "{take}");
        }
    }
}

#[test]
fn a_second_writer_obeys_its_timeout() {
    let (_dir, engine) = on_disk("writer");
    let mut owner = engine.open_session("master", "sa").unwrap();
    owner.execute_batch("CREATE TABLE a(id int PRIMARY KEY); CREATE TABLE b(id int PRIMARY KEY); BEGIN TRAN; INSERT a VALUES (1)").unwrap();
    let mut other = engine.open_session("master", "sa").unwrap();
    let start = Instant::now();
    let error = other.execute_batch("SET LOCK_TIMEOUT 100; BEGIN TRAN; INSERT b VALUES (1)").unwrap_err();
    assert_eq!(error.number, 1222);
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    owner.execute_batch("ROLLBACK").unwrap();
}

/// Two sessions change the same rows in another order than the one in which
/// they become the writer. SQL Server has no deadlock here, and SQLite would
/// have one.
#[test]
fn a_session_that_waits_to_write_does_not_deadlock() {
    let memory = Engine::new(Instance::in_memory().unwrap());
    let (_dir, disk) = on_disk("order");
    for engine in [&memory, &disk] {
        let mut setup = engine.open_session("master", "sa").unwrap();
        setup.execute_batch("CREATE TABLE dbo.t(id int PRIMARY KEY, v int); INSERT dbo.t VALUES (1, 0), (2, 0)").unwrap();
        for other in ["BEGIN TRAN; UPDATE dbo.t SET v += 1 WHERE id = 2; COMMIT", "UPDATE dbo.t SET v += 1 WHERE id = 2"] {
            let mut first = engine.open_session("master", "sa").unwrap();
            let mut second = engine.open_session("master", "sa").unwrap();
            // The first one has a row, but is not the writer yet.
            first.execute_batch("BEGIN TRAN; SELECT v FROM dbo.t WITH (UPDLOCK) WHERE id = 2").unwrap();
            let start = Instant::now();
            std::thread::scope(|scope| {
                let waits = scope.spawn(move || second.execute_batch(other).map(drop));
                std::thread::sleep(Duration::from_millis(500));
                first.execute_batch("UPDATE dbo.t SET v += 1 WHERE id = 1; SELECT v FROM dbo.t; UPDATE dbo.t SET v += 1 WHERE id = 2; COMMIT").unwrap();
                waits.join().unwrap().unwrap();
            });
            assert!(start.elapsed() < Duration::from_secs(5), "{other}: {:?}", start.elapsed());
        }
        assert_eq!(rows(&setup.execute_batch("SELECT v FROM dbo.t ORDER BY id").unwrap()), ["2", "4"]);
    }
}

/// Money moves between accounts while others read, in every isolation level.
#[test]
fn parallel_transfers_keep_the_balance() {
    let memory = Engine::new(Instance::in_memory().unwrap());
    let (_dir, disk) = on_disk("transfers");
    for engine in [&memory, &disk] {
        let mut setup = engine.open_session("master", "sa").unwrap();
        setup.execute_batch("CREATE TABLE dbo.acc(id int PRIMARY KEY, bal int NOT NULL); INSERT dbo.acc VALUES (1,100),(2,100),(3,100),(4,100),(5,100),(6,100)").unwrap();
        setup.execute_batch(
            "CREATE PROCEDURE dbo.move @a int, @b int, @m int AS
             DECLARE @have int = (SELECT bal FROM dbo.acc WITH (UPDLOCK) WHERE id = @a);
             IF @have >= @m BEGIN UPDATE dbo.acc SET bal -= @m WHERE id = @a; UPDATE dbo.acc SET bal += @m WHERE id = @b END").unwrap();
        std::thread::scope(|scope| for worker in 0..6_usize {
            scope.spawn(move || {
                let mut session = engine.open_session("master", "sa").unwrap();
                let level = ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"][worker % 3];
                session.execute_batch(&format!("SET TRANSACTION ISOLATION LEVEL {level}")).unwrap();
                for turn in 0..15 {
                    let (from, to) = ((worker + turn) % 6 + 1, (worker + turn * 5 + 2) % 6 + 1);
                    let sql = format!("BEGIN TRAN; EXEC dbo.move {from}, {to}, 7; COMMIT");
                    while let Err(error) = session.execute_batch(&sql) {
                        assert_eq!(error.number, 1205, "{error}");
                        session.execute_batch("IF @@TRANCOUNT > 0 ROLLBACK").unwrap();
                    }
                }
            });
        });
        assert_eq!(rows(&setup.execute_batch("SELECT SUM(bal) FROM dbo.acc UNION ALL SELECT COUNT(*) FROM dbo.acc WHERE bal < 0").unwrap()), ["600", "0"]);
    }
}

/// Tests that share one database and roll back what they did. A rollback in
/// memory stops the reads of others, and a failed statement keeps its
/// savepoint while its transaction becomes the writer.
#[test]
fn parallel_rollbacks_do_not_disturb_other_sessions() {
    let memory = Engine::new(Instance::in_memory().unwrap());
    let (_dir, disk) = on_disk("rollbacks");
    for engine in [&memory, &disk] {
        let mut setup = engine.open_session("master", "sa").unwrap();
        setup.execute_batch(
            "CREATE TABLE dbo.u(id int IDENTITY PRIMARY KEY, email varchar(40) NOT NULL UNIQUE);
             CREATE TABLE dbo.p(id int IDENTITY PRIMARY KEY, uid int NOT NULL REFERENCES dbo.u(id) ON DELETE CASCADE, score int NOT NULL CHECK (score >= 0));
             INSERT dbo.u(email) SELECT CONCAT('u', value) FROM GENERATE_SERIES(1, 50);
             INSERT dbo.p(uid, score) SELECT value % 50 + 1, value FROM GENERATE_SERIES(1, 500)").unwrap();
        std::thread::scope(|scope| for worker in 0..8_usize {
            scope.spawn(move || {
                let mut session = engine.open_session("master", "sa").unwrap();
                for turn in 0..12 {
                    let user = (worker * 12 + turn) % 50 + 1;
                    session.execute_batch("BEGIN TRAN").unwrap();
                    match (worker + turn) % 3 {
                        0 => for (sql, number) in [
                            ("INSERT dbo.u(email) VALUES ('u1')", 2627),
                            ("INSERT dbo.p(uid, score) VALUES (99999, 1)", 547),
                            ("UPDATE dbo.p SET score = -1 WHERE id = 5", 547),
                        ] {
                            assert_eq!(session.execute_batch(sql).unwrap_err().number, number, "{sql}");
                        },
                        1 => {
                            session.execute_batch(&format!("DELETE dbo.u WHERE id = {user}")).unwrap();
                            assert_eq!(rows(&session.execute_batch(&format!("SELECT COUNT(*) FROM dbo.p WHERE uid = {user}")).unwrap()), ["0"]);
                        }
                        _ => {
                            let sql = "SELECT COUNT(*) FROM dbo.u u JOIN dbo.p p ON p.uid = u.id WHERE u.id <= 50";
                            assert_eq!(rows(&session.execute_batch(sql).unwrap()), ["500"]);
                        }
                    }
                    session.execute_batch("ROLLBACK").unwrap();
                }
            });
        });
        assert_eq!(rows(&setup.execute_batch("SELECT COUNT(*) FROM dbo.u UNION ALL SELECT SUM(score) FROM dbo.p").unwrap()), ["50", "125250"]);
    }
}

/// A transaction that only reads row versions does not stop a writer.
#[test]
fn a_snapshot_transaction_does_not_block_writers() {
    let memory = Engine::new(Instance::in_memory().unwrap());
    let (_dir, disk) = on_disk("snapshot");
    for engine in [&memory, &disk] {
        let mut writer = engine.open_session("master", "sa").unwrap();
        writer.execute_batch("CREATE DATABASE versions; ALTER DATABASE versions SET ALLOW_SNAPSHOT_ISOLATION ON").unwrap();
        let mut writer = engine.open_session("versions", "sa").unwrap();
        writer.execute_batch("CREATE TABLE dbo.t(id int PRIMARY KEY, v int); INSERT dbo.t VALUES (1, 10), (2, 10)").unwrap();
        let mut reader = engine.open_session("versions", "sa").unwrap();
        let sum = "SELECT SUM(v) FROM dbo.t";
        reader.execute_batch("SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRAN").unwrap();
        assert_eq!(rows(&reader.execute_batch(sum).unwrap()), ["20"]);
        let start = Instant::now();
        writer.execute_batch("UPDATE dbo.t SET v = 50 WHERE id = 1").unwrap();
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
        assert_eq!(rows(&reader.execute_batch(sum).unwrap()), ["20"]);
        assert_eq!(reader.execute_batch("UPDATE dbo.t SET v = 0 WHERE id = 1").unwrap_err().number, 3960);
        assert_eq!(rows(&writer.execute_batch(sum).unwrap()), ["60"]);
    }
}
