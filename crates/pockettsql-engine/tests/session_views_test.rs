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

#[test]
fn execute_as_user_dbo_privilege_escalation_and_dbo_login_are_blocked() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch(
            "CREATE LOGIN plain WITH PASSWORD = 'Str0ng!Pass';
             CREATE LOGIN dbo WITH PASSWORD = 'Str0ng!Pass';
             CREATE DATABASE AppDb;",
        )
        .unwrap();

    // Unprivileged login `plain` cannot escalate via EXECUTE AS USER = 'dbo' or server DDL.
    let mut plain = engine.open_session("master", "plain").unwrap();
    assert_eq!(plain.execute_batch("EXECUTE AS USER = 'dbo';").unwrap_err().number, 15517);
    assert_eq!(plain.execute_batch("GRANT CONTROL SERVER TO plain;").unwrap_err().number, 15247);
    assert_eq!(plain.execute_batch("GRANT VIEW SERVER STATE TO plain;").unwrap_err().number, 15247);
    assert_eq!(plain.execute_batch("CREATE SERVER ROLE evil_role;").unwrap_err().number, 15247);
    assert_eq!(
        plain.execute_batch("ALTER SERVER ROLE sysadmin ADD MEMBER plain;").unwrap_err().number,
        15247
    );

    // A login literally named `dbo` is NOT sysadmin (#16).
    let mut dbo_login = engine.open_session("master", "dbo").unwrap();
    assert_eq!(rows(dbo_login.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["1"]]);
    assert_eq!(
        rows(dbo_login.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, 'SERVER', 'VIEW SERVER STATE')").unwrap()),
        [["0"]]
    );
    assert_eq!(
        dbo_login.execute_batch("GRANT VIEW SERVER STATE TO plain;").unwrap_err().number,
        15247
    );

    // Even when `sa` explicitly runs `EXECUTE AS USER = 'dbo'`, server-level DDL is rejected.
    admin.execute_batch("EXECUTE AS USER = 'dbo';").unwrap();
    assert_eq!(admin.execute_batch("GRANT VIEW SERVER STATE TO plain;").unwrap_err().number, 15247);
    assert_eq!(
        admin.execute_batch("ALTER SERVER ROLE sysadmin ADD MEMBER plain;").unwrap_err().number,
        15247
    );
    admin.execute_batch("REVERT;").unwrap();
}

#[test]
fn execute_as_user_sandbox_blocks_dmvs_and_server_permissions() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch(
            "CREATE LOGIN other_l WITH PASSWORD = 'Str0ng!Pass';
             CREATE USER lowpriv WITHOUT LOGIN;",
        )
        .unwrap();
    let mut other = engine.open_session("master", "other_l").unwrap();
    let other_spid: String = rows(other.execute_batch("SELECT @@SPID").unwrap())[0][0].clone();

    // Before impersonation, sa sees both sessions and holds VIEW SERVER STATE.
    assert_eq!(rows(admin.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["2"]]);
    assert_eq!(
        rows(admin.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, 'SERVER', 'VIEW SERVER STATE')").unwrap()),
        [["1"]]
    );

    // Under EXECUTE AS USER = 'lowpriv', server-level DMV visibility and permissions are sandboxed.
    admin.execute_batch("EXECUTE AS USER = 'lowpriv';").unwrap();
    assert_eq!(rows(admin.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["1"]]);
    let buf = rows(
        admin
            .execute_batch(&format!(
                "SELECT COUNT(*) FROM sys.dm_exec_input_buffer({other_spid}, 0) WHERE event_info IS NOT NULL"
            ))
            .unwrap(),
    );
    assert_eq!(buf, [["0"]], "impersonated DB user must not read another session's input buffer");
    assert_eq!(
        rows(admin.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW SERVER STATE')").unwrap()),
        [["0"]]
    );
    assert_eq!(
        rows(admin.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, 'SERVER', 'VIEW SERVER STATE')").unwrap()),
        [["0"]]
    );
    assert_eq!(
        rows(admin.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, NULL, 'SELECT')").unwrap()),
        [["0"]]
    );
    assert_eq!(
        rows(admin.execute_batch("SELECT COUNT(*) FROM sys.server_permissions WHERE grantee_principal_id = 1").unwrap()),
        [["0"]]
    );

    // After REVERT, sa regains server-level visibility.
    admin.execute_batch("REVERT;").unwrap();
    assert_eq!(rows(admin.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["2"]]);
    assert_eq!(
        rows(admin.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, 'SERVER', 'VIEW SERVER STATE')").unwrap()),
        [["1"]]
    );
}

#[test]
fn alter_and_drop_database_require_server_or_db_owner_privileges() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch(
            "CREATE DATABASE AppDb;
             CREATE LOGIN plain WITH PASSWORD = 'Str0ng!Pass';
             CREATE LOGIN app_owner WITH PASSWORD = 'Str0ng!Pass';
             CREATE USER lowpriv WITHOUT LOGIN;",
        )
        .unwrap();
    admin
        .execute_batch(
            "USE AppDb;
             CREATE USER app_owner FOR LOGIN app_owner;
             ALTER ROLE db_owner ADD MEMBER app_owner;
             USE master;
             ALTER DATABASE AppDb SET RESTRICTED_USER WITH ROLLBACK IMMEDIATE;",
        )
        .unwrap();

    // Unprivileged login cannot ALTER or DROP AppDb.
    let mut plain = engine.open_session("master", "plain").unwrap();
    assert_eq!(plain.execute_batch("ALTER DATABASE AppDb SET MULTI_USER;").unwrap_err().number, 5011);
    assert_eq!(plain.execute_batch("DROP DATABASE AppDb;").unwrap_err().number, 3701);

    // Impersonated DB user under sa also cannot ALTER or DROP AppDb.
    admin.execute_batch("EXECUTE AS USER = 'lowpriv';").unwrap();
    assert_eq!(admin.execute_batch("ALTER DATABASE AppDb SET MULTI_USER;").unwrap_err().number, 5011);
    assert_eq!(admin.execute_batch("DROP DATABASE AppDb;").unwrap_err().number, 3701);
    admin.execute_batch("REVERT;").unwrap();

    // db_owner member CAN alter AppDb (non-system DB) back to MULTI_USER.
    let mut owner_sess = engine.open_session("master", "app_owner").unwrap();
    owner_sess.execute_batch("ALTER DATABASE AppDb SET MULTI_USER;").unwrap();
    plain.execute_batch("USE AppDb;").unwrap();
}

#[test]
fn cross_database_queries_dml_exec_and_msdb_enforce_single_and_restricted_user() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch(
            "CREATE DATABASE AppDb;
             CREATE LOGIN plain WITH PASSWORD = 'Str0ng!Pass';",
        )
        .unwrap();
    admin
        .execute_batch("USE AppDb; CREATE TABLE dbo.Secrets(v INT); INSERT INTO dbo.Secrets VALUES (1);")
        .unwrap();
    admin
        .execute_batch("CREATE PROCEDURE dbo.p_read AS SELECT v FROM dbo.Secrets;")
        .unwrap();

    // RESTRICTED_USER blocks cross-DB SELECT, UPDATE, and EXEC from plain login on master.
    admin
        .execute_batch("USE master; ALTER DATABASE AppDb SET RESTRICTED_USER WITH ROLLBACK IMMEDIATE;")
        .unwrap();
    let mut plain = engine.open_session("master", "plain").unwrap();
    assert_eq!(plain.execute_batch("SELECT * FROM AppDb.dbo.Secrets;").unwrap_err().number, 916);
    assert_eq!(plain.execute_batch("UPDATE AppDb.dbo.Secrets SET v = 2;").unwrap_err().number, 916);
    assert_eq!(plain.execute_batch("EXEC AppDb.dbo.p_read;").unwrap_err().number, 916);

    // SINGLE_USER held by admin blocks cross-DB SELECT, UPDATE, and EXEC from another sa session on master.
    admin
        .execute_batch("USE AppDb; ALTER DATABASE AppDb SET SINGLE_USER WITH ROLLBACK IMMEDIATE;")
        .unwrap();
    let mut sa2 = engine.open_session("master", "sa").unwrap();
    assert_eq!(sa2.execute_batch("SELECT * FROM AppDb.dbo.Secrets;").unwrap_err().number, 924);
    assert_eq!(sa2.execute_batch("UPDATE AppDb.dbo.Secrets SET v = 2;").unwrap_err().number, 924);
    assert_eq!(sa2.execute_batch("EXEC AppDb.dbo.p_read;").unwrap_err().number, 924);

    // msdb is NOT exempt from SINGLE_USER enforcement (#14).
    admin
        .execute_batch("USE msdb; ALTER DATABASE msdb SET SINGLE_USER WITH ROLLBACK IMMEDIATE;")
        .unwrap();
    assert_eq!(sa2.execute_batch("USE msdb;").unwrap_err().number, 924);
    admin.execute_batch("ALTER DATABASE msdb SET MULTI_USER; USE master;").unwrap();
}

#[test]
fn single_user_atomic_concurrency_and_enlisted_tx_protection() {
    use std::sync::Barrier;

    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch("CREATE DATABASE AppDb; USE AppDb; CREATE TABLE dbo.t(v INT); USE master;")
        .unwrap();
    admin
        .execute_batch("ALTER DATABASE AppDb SET SINGLE_USER WITH ROLLBACK IMMEDIATE;")
        .unwrap();

    // 8 threads race to open_session("AppDb", "sa"): strictly 1 wins, 7 get Msg 924.
    let threads = 8;
    let barrier = Barrier::new(threads);
    let results: Vec<Result<(), i32>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    match engine.open_session("AppDb", "sa") {
                        Ok(sess) => {
                            std::thread::sleep(Duration::from_millis(30));
                            drop(sess);
                            Ok(())
                        }
                        Err(err) => Err(err.number),
                    }
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let successes = results.iter().filter(|r| r.is_ok()).count();
    let err_924 = results.iter().filter(|r| **r == Err(924)).count();
    assert_eq!(successes, 1, "expected exactly 1 session to enter SINGLE_USER DB, got {results:?}");
    assert_eq!(err_924, threads - 1, "expected remaining threads to get Msg 924, got {results:?}");

    // Enlisted transaction keeps SINGLE_USER pin even after switching to master (#5 Repro C).
    admin.execute_batch("USE AppDb; BEGIN TRAN; INSERT INTO dbo.t VALUES (7); USE master;").unwrap();
    let mut intruder = engine.open_session("master", "sa").unwrap();
    assert_eq!(intruder.execute_batch("USE AppDb;").unwrap_err().number, 924);
    // Session 1 can still re-enter its own enlisted DB and commit.
    admin.execute_batch("USE AppDb; COMMIT;").unwrap();
    assert_eq!(rows(admin.execute_batch("SELECT v FROM dbo.t").unwrap()), [["7"]]);
}

#[test]
fn restricted_user_allows_db_owner_and_no_wait_vs_rollback_immediate() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch(
            "CREATE DATABASE AppDb;
             CREATE LOGIN app_owner WITH PASSWORD = 'Str0ng!Pass';
             CREATE LOGIN plain WITH PASSWORD = 'Str0ng!Pass';",
        )
        .unwrap();
    admin
        .execute_batch(
            "USE AppDb;
             CREATE TABLE dbo.t(v INT);
             CREATE USER app_owner FOR LOGIN app_owner;
             ALTER ROLE db_owner ADD MEMBER app_owner;",
        )
        .unwrap();

    // Both admin and plain are inside AppDb; plain starts an uncommitted write transaction.
    let mut plain = engine.open_session("AppDb", "plain").unwrap();
    plain.execute_batch("BEGIN TRAN; INSERT INTO dbo.t VALUES (42);").unwrap();

    // WITH NO_WAIT fails with Msg 5070 (+ trailing 5069) while plain is connected.
    let no_wait_err = admin
        .execute_batch("ALTER DATABASE AppDb SET SINGLE_USER WITH NO_WAIT;")
        .unwrap_err();
    assert_eq!(no_wait_err.number, 5070, "expected 5070 on NO_WAIT, got {no_wait_err:?}");
    assert_eq!(
        no_wait_err.trailing_info.as_deref().map(|e| e.number),
        Some(5069),
        "expected trailing 5069"
    );

    // WITH ROLLBACK IMMEDIATE evicts plain and flips AppDb to SINGLE_USER.
    admin
        .execute_batch("ALTER DATABASE AppDb SET SINGLE_USER WITH ROLLBACK IMMEDIATE;")
        .unwrap();

    // Plain's next statement fails (evicted, Msg 924) and its open transaction is rolled back.
    let evict_err = plain.execute_batch("COMMIT;").unwrap_err();
    assert_eq!(evict_err.number, 924, "expected evicted session to fail with 924, got {evict_err:?}");
    assert_eq!(
        rows(admin.execute_batch("SELECT COUNT(*) FROM dbo.t").unwrap()),
        [["0"]],
        "evicted session's uncommitted row must be rolled back"
    );

    // RESTRICTED_USER lets db_owner member `app_owner` connect while rejecting `plain` with 916 (#6).
    admin
        .execute_batch("ALTER DATABASE AppDb SET RESTRICTED_USER WITH ROLLBACK IMMEDIATE;")
        .unwrap();
    let mut owner_conn = engine.open_session("AppDb", "app_owner").unwrap();
    assert_eq!(rows(owner_conn.execute_batch("SELECT DB_NAME()").unwrap()), [["AppDb"]]);
    assert_eq!(engine.open_session("AppDb", "plain").err().unwrap().number, 916);
}

#[test]
fn drop_login_and_drop_server_role_purge_permissions_without_resurrection() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch(
            "CREATE LOGIN temp_adm WITH PASSWORD = 'P1!';
             GRANT CONTROL SERVER TO temp_adm;
             ALTER SERVER ROLE sysadmin ADD MEMBER temp_adm;
             DROP LOGIN temp_adm;",
        )
        .unwrap();

    // No orphaned rows remain in sys.server_permissions.
    assert_eq!(
        rows(admin.execute_batch("SELECT COUNT(*) FROM sys.server_permissions WHERE permission_name = 'CONTROL SERVER'").unwrap()),
        [["0"]]
    );

    // Re-creating a login with the same name must NOT inherit old grants or sysadmin membership.
    admin.execute_batch("CREATE LOGIN temp_adm WITH PASSWORD = 'P2!';").unwrap();
    let mut recreated = engine.open_session("master", "temp_adm").unwrap();
    assert_eq!(
        rows(recreated.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, 'SERVER', 'CONTROL SERVER')").unwrap()),
        [["0"]]
    );
    assert_eq!(
        rows(recreated.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, 'SERVER', 'VIEW SERVER STATE')").unwrap()),
        [["0"]]
    );
    assert_eq!(rows(recreated.execute_batch("SELECT COUNT(*) FROM sys.dm_exec_sessions").unwrap()), [["1"]]);

    // Same for custom server roles.
    admin
        .execute_batch(
            "CREATE SERVER ROLE custom_mon;
             GRANT VIEW SERVER STATE TO custom_mon;
             DROP SERVER ROLE custom_mon;
             CREATE SERVER ROLE custom_mon;
             ALTER SERVER ROLE custom_mon ADD MEMBER temp_adm;",
        )
        .unwrap();
    assert_eq!(
        rows(recreated.execute_batch("SELECT HAS_PERMS_BY_NAME(NULL, 'SERVER', 'VIEW SERVER STATE')").unwrap()),
        [["0"]]
    );
}

#[test]
fn has_perms_by_name_server_scope_codes_visibility_and_master_requirement() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch(
            "CREATE DATABASE AppDb;
             CREATE LOGIN monitor WITH PASSWORD = 'Str0ng!Pass';
             CREATE LOGIN plain WITH PASSWORD = 'Str0ng!Pass';",
        )
        .unwrap();

    // Non-master DB raises Msg 4621 (even when DB is READ_ONLY!).
    admin.execute_batch("USE AppDb;").unwrap();
    assert_eq!(
        admin.execute_batch("GRANT VIEW SERVER STATE TO monitor;").unwrap_err().number,
        4621
    );
    admin.execute_batch("ALTER DATABASE AppDb SET READ_ONLY WITH ROLLBACK IMMEDIATE;").unwrap();
    assert_eq!(
        admin.execute_batch("GRANT VIEW SERVER STATE TO monitor;").unwrap_err().number,
        4621
    );
    admin.execute_batch("USE master;").unwrap();

    // Mixed server + DB permissions raise Msg 4606.
    assert_eq!(
        admin.execute_batch("GRANT VIEW SERVER STATE, SELECT TO monitor;").unwrap_err().number,
        4606
    );

    // Grant VIEW SERVER STATE and verify implications + canonical HAS_PERMS_BY_NAME forms (#9, #12).
    admin.execute_batch("GRANT VIEW SERVER STATE TO monitor;").unwrap();
    let mut monitor = engine.open_session("master", "monitor").unwrap();
    assert_eq!(
        rows(
            monitor
                .execute_batch(
                    "SELECT HAS_PERMS_BY_NAME(NULL, 'SERVER', 'VIEW SERVER STATE'),
                            HAS_PERMS_BY_NAME(NULL, 'SERVER', 'VIEW SERVER PERFORMANCE STATE'),
                            HAS_PERMS_BY_NAME(NULL, 'SERVER', 'VIEW SERVER SECURITY STATE'),
                            HAS_PERMS_BY_NAME('bogus', 'SERVER', 'VIEW SERVER STATE'),
                            HAS_PERMS_BY_NAME(NULL, 'SERVER', 'SELECT'),
                            HAS_PERMS_BY_NAME(NULL, NULL, 'SELECT')"
                )
                .unwrap()
        ),
        [["1", "1", "1", "NULL", "NULL", "1"]]
    );

    // Exact 4-char type codes (#13) and server role grantee_principal_id (#10).
    assert_eq!(
        pockettsql_catalog::functions::server_permission_code("ADMINISTER BULK OPERATIONS"),
        Some("ADBO")
    );
    admin
        .execute_batch(
            "GRANT SHUTDOWN, VIEW SERVER SECURITY STATE, VIEW ANY DATABASE, ALTER ANY LOGIN,
                   ALTER SERVER STATE, ALTER ANY CONNECTION, CREATE ANY DATABASE TO monitor;
             GRANT VIEW SERVER STATE TO securityadmin;",
        )
        .unwrap();
    let codes = rows(
        admin
            .execute_batch(
                "SELECT permission_name, RTRIM(type) FROM sys.server_permissions
                 WHERE permission_name IN (
                     'SHUTDOWN', 'VIEW SERVER SECURITY STATE', 'VIEW ANY DATABASE',
                     'ALTER ANY LOGIN', 'ALTER SERVER STATE', 'ALTER ANY CONNECTION',
                     'CREATE ANY DATABASE'
                 )
                 ORDER BY permission_name",
            )
            .unwrap(),
    );
    assert_eq!(
        codes,
        vec![
            vec!["ALTER ANY CONNECTION", "ALAC"],
            vec!["ALTER ANY LOGIN", "ALLG"],
            vec!["ALTER SERVER STATE", "ALSS"],
            vec!["CREATE ANY DATABASE", "CRDB"],
            vec!["SHUTDOWN", "SHDN"],
            vec!["VIEW ANY DATABASE", "VWDB"],
            vec!["VIEW SERVER SECURITY STATE", "VWSE"],
        ]
    );
    let secadmin_id = rows(
        admin
            .execute_batch(
                "SELECT grantee_principal_id FROM sys.server_permissions
                 WHERE permission_name = 'VIEW SERVER STATE' AND grantee_principal_id = 4",
            )
            .unwrap(),
    );
    assert_eq!(secadmin_id, [["4"]], "securityadmin must resolve to principal_id 4, not public (2)");

    // Visibility filter (#10 Repro D): plain login must not see monitor's or sa's server permissions.
    let mut plain = engine.open_session("master", "plain").unwrap();
    assert_eq!(
        rows(plain.execute_batch("SELECT COUNT(*) FROM sys.server_permissions").unwrap()),
        [["0"]]
    );
}

#[test]
fn reopen_v3_directory_upgrades_to_v4_and_offline_invalidates_pool() {
    let dir = std::env::temp_dir().join(format!("pql_sec_v4_{}", uuid::Uuid::new_v4()));
    {
        let inst = Instance::open_dir(&dir).unwrap();
        let engine = Engine::new(inst);
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE DATABASE AppDb; CREATE LOGIN mon WITH PASSWORD = 'Str0ng!Pass';")
            .unwrap();
        // Open and drop a session on AppDb to populate SHARD_CONN_POOL, then take AppDb OFFLINE (#15).
        let app_s = engine.open_session("AppDb", "sa").unwrap();
        drop(app_s);
        s.execute_batch("ALTER DATABASE AppDb SET OFFLINE WITH ROLLBACK IMMEDIATE;").unwrap();
        assert_eq!(engine.open_session("AppDb", "sa").err().unwrap().number, 942);
    }

    // Simulate a persisted v3 master.db without __master_server_permissions and with a stale view.
    {
        let conn = rusqlite::Connection::open(dir.join("master.db")).unwrap();
        let ver: i64 = conn.query_row("PRAGMA main.user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(ver, 4);
        conn.execute_batch(
            "DROP TABLE IF EXISTS __master_server_permissions;
             CREATE VIEW main.__view_sys_server_permissions AS SELECT 1 AS stale;
             PRAGMA main.user_version = 3;",
        )
        .unwrap();
    }

    // Reopen: bootstrap upgrades v3 -> v4, recreates __master_server_permissions, and drops stale view (#11).
    {
        let inst = Instance::open_dir(&dir).unwrap();
        let engine = Engine::new(inst);
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("GRANT VIEW SERVER STATE TO mon;").unwrap();
        assert_eq!(
            rows(s.execute_batch("SELECT permission_name FROM sys.server_permissions WHERE permission_name = 'VIEW SERVER STATE'").unwrap()),
            [["VIEW SERVER STATE"]]
        );
    }
    {
        let conn = rusqlite::Connection::open(dir.join("master.db")).unwrap();
        let ver: i64 = conn.query_row("PRAGMA main.user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(ver, 4);
        let stale_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type = 'view' AND name = '__view_sys_server_permissions')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!stale_exists, "stale non-core view must be dropped on v3 -> v4 upgrade");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
