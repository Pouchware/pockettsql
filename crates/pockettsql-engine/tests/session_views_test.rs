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

#[test]
fn view_server_state_grant_revoke_and_deny_control_session_visibility() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch("CREATE LOGIN monitor WITH PASSWORD = 'Str0ng!Pass'; CREATE TABLE t(k int PRIMARY KEY);")
        .unwrap();
    let mut monitor = engine.open_session("master", "monitor").unwrap();

    // Initially plain login sees only itself.
    assert_eq!(rows(monitor.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["1"]]);
    assert_eq!(rows(monitor.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW SERVER STATE')").unwrap()), [["0"]]);

    // After GRANT VIEW SERVER STATE, monitor sees both sessions, HAS_PERMS_BY_NAME = 1, sys.server_permissions lists it, and admin's locks are visible.
    admin.execute_batch("GRANT VIEW SERVER STATE TO monitor").unwrap();
    assert_eq!(rows(monitor.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["2"]]);
    assert_eq!(rows(monitor.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW SERVER STATE')").unwrap()), [["1"]]);
    assert_eq!(
        rows(admin.execute_batch("SELECT permission_name, state_desc FROM sys.server_permissions WHERE permission_name = 'VIEW SERVER STATE'").unwrap()),
        [["VIEW SERVER STATE", "GRANT"]]
    );
    admin.execute_batch("BEGIN TRAN; INSERT t VALUES (1);").unwrap();
    let seen_locks: i64 = rows(monitor.execute_batch("SELECT COUNT(*) FROM sys.dm_tran_locks").unwrap())[0][0]
        .parse()
        .unwrap();
    assert!(seen_locks >= 1, "expected monitor with VIEW SERVER STATE to see locks");
    admin.execute_batch("ROLLBACK").unwrap();

    // After DENY VIEW SERVER STATE, monitor again sees only itself.
    admin.execute_batch("DENY VIEW SERVER STATE TO monitor").unwrap();
    assert_eq!(rows(monitor.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["1"]]);

    // After GRANT then REVOKE, monitor sees only itself.
    admin.execute_batch("GRANT VIEW SERVER STATE TO monitor").unwrap();
    assert_eq!(rows(monitor.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["2"]]);
    admin.execute_batch("REVOKE VIEW SERVER STATE FROM monitor").unwrap();
    assert_eq!(rows(monitor.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["1"]]);
}

#[test]
fn single_user_rejects_second_session_with_924_and_restricted_user_rejects_plain_with_916() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch("CREATE DATABASE AppDb; CREATE LOGIN plain WITH PASSWORD = 'Str0ng!Pass';")
        .unwrap();

    // Put AppDb into SINGLE_USER while admin is connected to AppDb.
    admin.execute_batch("USE AppDb; ALTER DATABASE AppDb SET SINGLE_USER WITH ROLLBACK IMMEDIATE;").unwrap();

    // A second connection opening directly into AppDb fails with Msg 924.
    let err = engine.open_session("AppDb", "sa").err().expect("expected SINGLE_USER error");
    assert_eq!(err.number, 924, "expected 924 on open_session, got {err:?}");

    // Another session on master trying `USE AppDb` also fails with Msg 924.
    let mut other = engine.open_session("master", "sa").unwrap();
    let use_err = other.execute_batch("USE AppDb").unwrap_err();
    assert_eq!(use_err.number, 924, "expected 924 on USE, got {use_err:?}");

    // Once admin leaves AppDb, `other` can enter AppDb.
    admin.execute_batch("USE master").unwrap();
    other.execute_batch("USE AppDb").unwrap();

    // RESTRICTED_USER lets sysadmin in but rejects a plain login with Msg 916.
    other.execute_batch("ALTER DATABASE AppDb SET RESTRICTED_USER WITH ROLLBACK IMMEDIATE;").unwrap();
    let plain_err = engine.open_session("AppDb", "plain").err().expect("expected RESTRICTED_USER error");
    assert_eq!(plain_err.number, 916, "expected 916 on RESTRICTED_USER, got {plain_err:?}");
    let mut plain = engine.open_session("master", "plain").unwrap();
    let plain_use_err = plain.execute_batch("USE AppDb").unwrap_err();
    assert_eq!(plain_use_err.number, 916, "expected 916 on USE RESTRICTED_USER, got {plain_use_err:?}");

    // Back to MULTI_USER lets plain login in.
    other.execute_batch("ALTER DATABASE AppDb SET MULTI_USER;").unwrap();
    plain.execute_batch("USE AppDb").unwrap();
}
