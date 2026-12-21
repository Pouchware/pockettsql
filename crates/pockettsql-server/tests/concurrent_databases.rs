//! Parallel test runners give every worker its own database. Catalog work
//! in one session must not surface storage lock errors in another.
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlValue};

fn workload(instance: std::sync::Arc<Instance>) {
    let engine = Engine::new(instance);
    let failures = std::sync::Mutex::new(std::collections::BTreeMap::<String, usize>::new());
    std::thread::scope(|scope| {
        for worker in 0..6 {
            let (engine, failures) = (&engine, &failures);
            scope.spawn(move || {
                for round in 0..8 {
                    let db = format!("Parallel_{worker}_{round}");
                    let note = |step: &str, e: pockettsql_types::SqlError| {
                        *failures.lock().unwrap().entry(format!("{step}: {} {}", e.number, e.message)).or_default() += 1;
                    };
                    let mut s = match engine.open_session("master", "sa") {
                        Ok(s) => s,
                        Err(e) => { note("open", e); continue; }
                    };
                    for sql in [
                        format!("CREATE DATABASE {db}"),
                        format!("ALTER DATABASE {db} SET COMPATIBILITY_LEVEL = 150"),
                        format!("USE {db}"),
                        "CREATE TABLE t(i int IDENTITY PRIMARY KEY, v int); INSERT t VALUES(1),(2)".into(),
                        "SELECT COUNT(*) FROM sys.databases WHERE name = DB_NAME()".into(),
                        "SELECT SUM(v) FROM t".into(),
                        "USE master".into(),
                        format!("DROP DATABASE {db}"),
                    ] {
                        match s.execute_batch(&sql) {
                            Err(e) => note(sql.split_whitespace().next().unwrap(), e),
                            Ok(out) => if let Some(ExecOutput::ResultSet(rows)) = out.first() {
                                let want = if sql.contains("SUM") { 3 } else { 1 };
                                if rows.rows != [[SqlValue::Int(want)]] {
                                    note("value", pockettsql_types::SqlError::internal(format!("{sql} {:?}", rows.rows)));
                                }
                            },
                        }
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn memory_databases_are_independent_across_sessions() {
    workload(Instance::in_memory().unwrap());
}

#[test]
fn disk_databases_are_independent_across_sessions() {
    let dir = std::env::temp_dir().join(format!("pql-parallel-{}", std::process::id()));
    workload(Instance::open_dir(&dir).unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}

/// Sessions sharing one database must be able to create their own objects.
fn shared_database(instance: std::sync::Arc<Instance>) {
    let engine = Engine::new(instance);
    let failures = std::sync::Mutex::new(std::collections::BTreeMap::<String, usize>::new());
    std::thread::scope(|scope| {
        for worker in 0..6 {
            let (engine, failures) = (&engine, &failures);
            scope.spawn(move || {
                let mut s = engine.open_session("master", "sa").unwrap();
                for round in 0..10 {
                    let t = format!("shared_{worker}_{round}");
                    for sql in [
                        format!("CREATE TABLE {t}(i int PRIMARY KEY, v int)"),
                        format!("INSERT {t} VALUES(1,10),(2,20)"),
                        format!("CREATE INDEX ix ON {t}(v)"),
                        format!("BEGIN TRAN; UPDATE {t} SET v=v+1; COMMIT"),
                        format!("SELECT SUM(v) FROM {t}"),
                        format!("ALTER TABLE {t} ADD extra int NULL"),
                        "SELECT COUNT(*) FROM sys.tables WHERE name = 'absent'".into(),
                        format!("DROP TABLE {t}"),
                    ] {
                        let step = sql.split_whitespace().take(2).collect::<Vec<_>>().join(" ").replace(&t, "t");
                        match s.execute_batch(&sql) {
                            Err(e) => *failures.lock().unwrap().entry(format!("{step}: {} {}", e.number, e.message.replace(&t, "t"))).or_default() += 1,
                            Ok(out) => if let Some(ExecOutput::ResultSet(rows)) = out.first() {
                                let want = if sql.contains("SUM") { 32 } else { 0 };
                                if rows.rows != [[SqlValue::Int(want)]] {
                                    *failures.lock().unwrap().entry(format!("{step}: {:?}", rows.rows)).or_default() += 1;
                                }
                            },
                        }
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn memory_sessions_create_independent_tables() {
    shared_database(Instance::in_memory().unwrap());
}

#[test]
fn disk_sessions_create_independent_tables() {
    let dir = std::env::temp_dir().join(format!("pql-shared-{}", std::process::id()));
    shared_database(Instance::open_dir(&dir).unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}
