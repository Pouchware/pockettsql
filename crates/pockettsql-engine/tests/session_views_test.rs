//! What one session sees of the others.
use std::time::{Duration, Instant};

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlValue};

const WAITS: &str = "SELECT r.session_id, r.blocking_session_id, r.status, r.command, r.wait_type, q.text, t.wait_type
    FROM sys.dm_exec_requests r CROSS APPLY sys.dm_exec_sql_text(r.sql_handle) q
    JOIN sys.dm_os_waiting_tasks t ON t.session_id = r.session_id";

fn rows(out: Vec<ExecOutput>) -> Vec<Vec<String>> {
    let set = out.into_iter().find_map(|o| if let ExecOutput::ResultSet(set) = o { Some(set) } else { None });
    set.expect("a result set").rows.iter().map(|row| row.iter().map(SqlValue::to_display_string).collect()).collect()
}

#[test]
fn owner_sees_who_waits_and_a_plain_login_sees_only_itself() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut owner = engine.open_session("master", "sa").unwrap();
    owner.execute_batch("CREATE LOGIN plain WITH PASSWORD = 'Str0ng!Pass'; CREATE TABLE t(k int PRIMARY KEY, v int); INSERT t VALUES(1, 1)").unwrap();
    let mut plain = engine.open_session("tempdb", "plain").unwrap();
    owner.execute_batch("BEGIN TRAN; SELECT k FROM t WITH (HOLDLOCK)").unwrap();
    let mut writer = engine.open_session("master", "sa").unwrap();
    let write = "UPDATE t SET v = v + 1 WHERE k = 1";
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| writer.execute_batch(write).map(|_| ()));
        let start = Instant::now();
        let mut seen: Vec<Vec<String>> = Vec::new();
        // The views are read one after the other. The wait can begin between them.
        while seen.first().is_none_or(|row| row[2] != "suspended") && start.elapsed() < Duration::from_secs(10) {
            seen = rows(owner.execute_batch(WAITS).unwrap());
            std::thread::sleep(Duration::from_millis(5));
        }
        let own = rows(plain.execute_batch("SELECT COUNT(*), MIN(session_id) - @@SPID FROM sys.dm_exec_sessions").unwrap());
        let locks = rows(plain.execute_batch("SELECT COUNT(*) FROM sys.dm_tran_locks").unwrap());
        owner.execute_batch("ROLLBACK").unwrap();
        waiting.join().unwrap().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0][2..], ["suspended", "UPDATE", "LCK_M_X", write, "LCK_M_X"]);
        assert_ne!(seen[0][0], seen[0][1]);
        assert_eq!((own, locks), (vec![vec!["1".to_owned(), "0".to_owned()]], vec![vec!["0".to_owned()]]));
    });
    assert!(rows(owner.execute_batch(WAITS).unwrap()).is_empty());
    drop(writer);
    assert_eq!(rows(owner.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["2"]]);
}
