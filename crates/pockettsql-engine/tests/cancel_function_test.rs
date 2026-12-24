//! A statement that is slow only because of its function takes an attention.
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

fn exercise(engine: &Engine) {
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE t (id int PRIMARY KEY, v int)").unwrap();
    s.execute_batch("INSERT t SELECT value, 1 FROM GENERATE_SERIES(1, 20000)").unwrap();
    s.execute_batch("CREATE FUNCTION f(@n int) RETURNS int AS BEGIN DECLARE @i int = 0; WHILE @i < 5000 SET @i += 1; RETURN @i END").unwrap();
    for statement in [
        "SELECT SUM(dbo.f(id)) FROM t",
        "SELECT dbo.f(id) FROM t WHERE dbo.f(id) < 0",
        "UPDATE t SET v = dbo.f(id)",
        "DELETE FROM t WHERE dbo.f(id) > 0",
    ] {
        // The attention also comes while names are looked up.
        for wait in [1, 30, 150, 400] {
            let (handle, flag) = s.interrupt_handle();
            let started = Instant::now();
            let client = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(wait));
                flag.store(true, Ordering::Release);
                handle.interrupt();
            });
            let result = s.execute_batch(statement);
            let took = started.elapsed();
            client.join().unwrap();
            assert!(took < Duration::from_secs(3), "{statement} {wait}: {took:?}");
            let error = result.unwrap_err();
            assert!(error.is_attention(), "{statement} {wait}: {error:?}");
            let left = s.execute_batch("SELECT CONCAT(COUNT(*), ':', SUM(v)) FROM t").unwrap();
            assert!(format!("{left:?}").contains("20000:20000"), "{statement} {wait}: {left:?}");
        }
    }
}

#[test]
fn a_slow_function_takes_an_attention_in_memory() {
    exercise(&Engine::new(Instance::in_memory().unwrap()));
}

#[test]
fn a_slow_function_takes_an_attention_on_disk() {
    let path = std::env::temp_dir().join(format!("pockettsql-cancel-{}", std::process::id()));
    exercise(&Engine::new(Instance::open_dir(&path).unwrap()));
    std::fs::remove_dir_all(&path).unwrap();
}
