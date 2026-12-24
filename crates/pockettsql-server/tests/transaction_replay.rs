use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, RpcCall, RpcParam};
use pockettsql_types::{ExecOutput, SqlType, SqlValue};

#[test]
fn savepoint_replay_preserves_batch_scope_and_commit_boundary() {
    for mode in ["sql", "rpc", "direct", "mixed"] {
        let dir = std::env::temp_dir().join(format!("pql-tx-{}-{mode}", std::process::id()));
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        let ddl = "CREATE TABLE t(id INT PRIMARY KEY)";
        s.execute_batch(ddl).unwrap();
        engine
            .instance()
            .set_wal_archive_dir(Some(dir.clone()))
            .unwrap();
        let archive = engine.instance().wal_archiver();
        let read = || archive.entries_after_seq("master", 0).unwrap();
        let mut send = |sql: &str| {
            if mode == "rpc" {
                let before = s.trancount();
                let result = s.execute_rpc(RpcCall {
                    proc_name: "sp_executesql".into(),
                    proc_id: Some(10),
                    params: vec![RpcParam::simple(
                        None,
                        SqlValue::String(sql.into()),
                        SqlType::NVarChar(None),
                        false,
                    )],
                });
                // SQL Edge reports 266 after EXEC changes depth, including
                // a nested BEGIN or COMMIT. The change itself survives.
                let expected = match sql {
                    "BEGIN TRAN" => before + 1,
                    "COMMIT" => before - 1,
                    "ROLLBACK" => 0,
                    _ => before,
                };
                if expected != before {
                    let err = result.unwrap_err();
                    assert_eq!((err.number, err.severity, err.state), (266, 16, 2));
                } else {
                    result.unwrap();
                }
                assert_eq!(s.trancount(), expected);
            } else if mode == "direct" {
                match sql {
                    "BEGIN TRAN" => s.begin_tx().unwrap(),
                    "SAVE TRAN mark" => s.save_tx("mark").unwrap(),
                    "ROLLBACK TRAN mark" => s.rollback_tx(Some("mark")).unwrap(),
                    "COMMIT" => s.commit_tx().unwrap(),
                    "ROLLBACK" => s.rollback_tx(None).unwrap(),
                    _ => {
                        s.execute_batch(sql).unwrap();
                    }
                }
            } else {
                s.execute_batch(sql).unwrap();
            }
        };
        send("BEGIN TRAN");
        send("INSERT t VALUES(99)");
        send("ROLLBACK");
        assert!(read().is_empty());
        if mode == "mixed" {
            send("BEGIN TRAN; INSERT t VALUES(1)");
        } else {
            send("BEGIN TRAN");
            send("INSERT t VALUES(1)");
        }
        send("SAVE TRAN mark");
        send("DECLARE @x INT = 2; INSERT t VALUES(@x) -- canceled");
        send("ROLLBACK TRAN mark");
        send("BEGIN TRAN");
        send("DECLARE @x INT = 3; INSERT t VALUES(@x)");
        send("COMMIT");
        assert!(read().is_empty());
        if mode == "mixed" {
            send("INSERT t VALUES(4); COMMIT");
        } else {
            send("INSERT t VALUES(4)");
            send("COMMIT");
        }
        let log = read();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(log.len(), 1, "{mode}: {log:?}");
        let other = Engine::new(Instance::in_memory().unwrap());
        let mut r = other.open_session("master", "sa").unwrap();
        r.set_replay_mode(true);
        r.execute_batch(ddl).unwrap();
        r.execute_batch(&log[0].sql).unwrap();
        assert_eq!(r.trancount(), 0);
        for session in [&mut s, &mut r] {
            let output = session
                .execute_batch("SELECT id FROM t ORDER BY id")
                .unwrap();
            let ExecOutput::ResultSet(set) = &output[0] else {
                panic!()
            };
            assert_eq!(
                set.rows,
                vec![
                    vec![SqlValue::Int(1)],
                    vec![SqlValue::Int(3)],
                    vec![SqlValue::Int(4)]
                ],
                "{mode}"
            );
        }
    }
}

struct RejectWrites(std::sync::atomic::AtomicUsize);

impl pockettsql_catalog::ReplicationHook for RejectWrites {
    fn is_leader(&self) -> bool {
        true
    }
    fn replicate_write(&self, _: &str, _: &str) -> Result<(), pockettsql_types::SqlError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Err(pockettsql_types::SqlError::internal("quorum unavailable"))
    }
}

#[test]
fn rejected_replication_keeps_dml_private() {
    for rpc in [false, true] {
        let dir = std::env::temp_dir().join(format!("pql-reject-{}-{rpc}", std::process::id()));
        let instance = Instance::open_dir(dir.join("data")).unwrap();
        let engine = Engine::new(instance.clone());
        let mut writer = engine.open_session("master", "sa").unwrap();
        writer
            .execute_batch("CREATE TABLE t(i INT PRIMARY KEY); INSERT t VALUES(1)")
            .unwrap();
        let mut observer = engine.open_session("master", "sa").unwrap();
        let hook = std::sync::Arc::new(RejectWrites(Default::default()));
        instance.set_replication_hook(Some(hook.clone()));
        instance.set_wal_archive_dir(Some(dir.join("wal"))).unwrap();
        for sql in [
            "INSERT t VALUES(2)",
            "UPDATE t SET i=3",
            "DELETE FROM t",
            "INSERT t VALUES(2); THROW 51001, N'failure', 5;",
        ] {
            let result = if rpc {
                writer.execute_rpc(RpcCall {
                    proc_name: "sp_executesql".into(),
                    proc_id: Some(10),
                    params: vec![RpcParam::simple(
                        None,
                        SqlValue::String(sql.into()),
                        SqlType::NVarChar(None),
                        false,
                    )],
                })
            } else {
                writer.execute_batch(sql)
            };
            let error = result.unwrap_err();
            assert!(error.message.contains("quorum unavailable"), "{error}");
            for s in [&mut writer, &mut observer] {
                let result = s.execute_batch("SELECT i FROM t").unwrap();
                let ExecOutput::ResultSet(rows) = &result[0] else {
                    panic!()
                };
                assert_eq!(rows.rows, vec![vec![SqlValue::Int(1)]], "{sql}, rpc={rpc}");
            }
            assert!(
                instance
                    .wal_archiver()
                    .entries_after_seq("master", 0)
                    .unwrap()
                    .is_empty()
            );
        }
        assert_eq!(hook.0.load(std::sync::atomic::Ordering::Relaxed), 4);
        drop((writer, observer, engine, instance));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn skipped_writes_never_reach_a_replica() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(instance.clone());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE t(i INT)").unwrap();
    let hook = std::sync::Arc::new(RejectWrites(Default::default()));
    instance.set_replication_hook(Some(hook.clone()));
    for mode in [
        "NOEXEC",
        "PARSEONLY",
        "SHOWPLAN_TEXT",
        "SHOWPLAN_XML",
        "SHOWPLAN_ALL",
    ] {
        s.execute_batch(&format!("SET {mode} ON")).unwrap();
        s.execute_batch("INSERT t VALUES(1)").unwrap();
        s.execute_batch(&format!("SET {mode} OFF")).unwrap();
        let result = s.execute_batch("SELECT i FROM t").unwrap();
        let ExecOutput::ResultSet(rows) = &result[0] else {
            panic!()
        };
        assert!(rows.rows.is_empty(), "{mode}");
    }
    assert_eq!(hook.0.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn rejected_bulk_payload_is_rolled_back_as_one_write() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(instance.clone());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE t(i INT)").unwrap();
    let hook = std::sync::Arc::new(RejectWrites(Default::default()));
    instance.set_replication_hook(Some(hook.clone()));
    s.execute_batch("INSERT BULK t(i INT)").unwrap();
    let err = s
        .execute_bulk_rows(
            &["i".into()],
            vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]],
        )
        .unwrap_err();
    assert!(err.message.contains("quorum unavailable"), "{err}");
    assert_eq!(hook.0.load(std::sync::atomic::Ordering::Relaxed), 1);
    let result = s.execute_batch("SELECT i FROM t").unwrap();
    let ExecOutput::ResultSet(rows) = &result[0] else {
        panic!()
    };
    assert!(rows.rows.is_empty());
}

#[test]
fn rejected_explicit_commit_cannot_leak_rows() {
    for mode in ["sql", "direct", "rpc", "one_batch"] {
        let instance = Instance::in_memory().unwrap();
        let engine = Engine::new(instance.clone());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE t(i INT)").unwrap();
        let hook = std::sync::Arc::new(RejectWrites(Default::default()));
        instance.set_replication_hook(Some(hook.clone()));
        if mode != "one_batch" {
            s.execute_batch("BEGIN TRAN").unwrap();
            s.execute_batch("INSERT t VALUES(7)").unwrap();
        }
        let error = match mode {
            "one_batch" => s
                .execute_batch("BEGIN TRAN; INSERT t VALUES(7); COMMIT TRAN")
                .unwrap_err(),
            "direct" => s.commit_tx().unwrap_err(),
            "rpc" => s
                .execute_rpc(RpcCall {
                    proc_name: "sp_executesql".into(),
                    proc_id: Some(10),
                    params: vec![RpcParam::simple(
                        None,
                        SqlValue::String("COMMIT TRAN".into()),
                        SqlType::NVarChar(None),
                        false,
                    )],
                })
                .unwrap_err(),
            _ => s.execute_batch("COMMIT TRAN").unwrap_err(),
        };
        assert!(error.message.contains("quorum unavailable"), "{error}");
        assert_eq!(hook.0.load(std::sync::atomic::Ordering::Relaxed), 1);
        if s.trancount() > 0 {
            assert_eq!(s.commit_tx().unwrap_err().number, 3930);
            s.rollback_tx(None).unwrap();
        }
        let result = s.execute_batch("SELECT i FROM t").unwrap();
        let ExecOutput::ResultSet(rows) = &result[0] else {
            panic!()
        };
        assert!(rows.rows.is_empty(), "{mode}");
    }
}

#[derive(Default)]
struct Votes(std::sync::Mutex<Vec<(String, bool)>>);
impl pockettsql_catalog::ReplicationHook for Votes {
    fn is_leader(&self) -> bool {
        true
    }
    fn replicate_write(&self, _: &str, _: &str) -> Result<(), pockettsql_types::SqlError> {
        panic!("publication after local commit");
    }
    fn replicate_pending(
        &self,
        _: &str,
        sql: &str,
    ) -> Result<Option<u64>, pockettsql_types::SqlError> {
        let mut votes = self.0.lock().unwrap();
        votes.push((sql.into(), false));
        Ok(Some(votes.len() as u64))
    }
    fn finish_local_commit(&self, id: u64, ok: bool) -> Result<(), pockettsql_types::SqlError> {
        let mut votes = self.0.lock().unwrap();
        let vote = &mut votes[usize::try_from(id).unwrap() - 1];
        assert!(!vote.1);
        assert!(ok);
        vote.1 = true;
        Ok(())
    }
}

#[test]
fn successful_votes_publish_one_replayable_unit_per_commit() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(instance.clone());
    let mut writer = engine.open_session("master", "sa").unwrap();
    let ddl = "CREATE TABLE t(i INT PRIMARY KEY)";
    writer.execute_batch(ddl).unwrap();
    let hook = std::sync::Arc::new(Votes::default());
    instance.set_replication_hook(Some(hook.clone()));
    writer.execute_batch("INSERT t VALUES(1)").unwrap();
    writer.begin_tx().unwrap();
    writer.execute_batch("INSERT t VALUES(2)").unwrap();
    writer.save_tx("mark").unwrap();
    writer.execute_batch("INSERT t VALUES(3)").unwrap();
    writer.rollback_tx(Some("mark")).unwrap();
    writer.commit_tx().unwrap();
    writer
        .execute_batch("BEGIN TRAN; INSERT t VALUES(4); COMMIT")
        .unwrap();
    writer.execute_batch("BEGIN TRAN").unwrap();
    writer.execute_batch("INSERT t VALUES(5)").unwrap();
    writer.execute_batch("COMMIT").unwrap();
    let copy = Engine::new(Instance::in_memory().unwrap());
    let mut reader = copy.open_session("master", "sa").unwrap();
    reader.execute_batch(ddl).unwrap();
    let votes = hook.0.lock().unwrap();
    assert_eq!(votes.len(), 4);
    for (sql, committed) in votes.iter() {
        assert!(committed);
        reader.execute_batch(sql).unwrap();
        assert_eq!(reader.trancount(), 0);
    }
    for session in [&mut writer, &mut reader] {
        let result = session.execute_batch("SELECT i FROM t ORDER BY i").unwrap();
        let ExecOutput::ResultSet(rows) = &result[0] else {
            panic!()
        };
        assert_eq!(rows.rows, [1, 2, 4, 5].map(|n| vec![SqlValue::Int(n)]));
    }
}

struct Follower;
impl pockettsql_catalog::ReplicationHook for Follower {
    fn is_leader(&self) -> bool {
        false
    }
    fn replicate_write(&self, _: &str, _: &str) -> Result<(), pockettsql_types::SqlError> {
        panic!("a read-only replica cannot publish writes")
    }
}

#[test]
fn select_into_requires_a_write_vote_and_read_only_selects_do_not() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(instance.clone());
    let mut s = engine.open_session("master", "sa").unwrap();
    instance.set_replication_hook(Some(std::sync::Arc::new(Follower)));
    s.execute_batch("SELECT 1 AS i").unwrap();
    for sql in [
        "SELECT 1 AS i INTO target",
        "IF 1=1 SELECT 1 AS i INTO target",
    ] {
        assert_eq!(s.execute_batch(sql).unwrap_err().number, 3906);
    }
    instance.set_replication_hook(Some(std::sync::Arc::new(RejectWrites(Default::default()))));
    let err = s.execute_batch("SELECT 1 AS i INTO target").unwrap_err();
    assert!(err.message.contains("quorum unavailable"), "{err}");
    assert_eq!(
        s.execute_batch("SELECT * FROM target").unwrap_err().number,
        208
    );
}

#[test]
fn plan_only_select_into_cannot_create_a_table() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for mode in ["SHOWPLAN_TEXT", "SHOWPLAN_XML", "SHOWPLAN_ALL"] {
        s.execute_batch(&format!("SET {mode} ON")).unwrap();
        let out = s.execute_batch("SELECT 1 AS i INTO ghost").unwrap();
        s.execute_batch(&format!("SET {mode} OFF")).unwrap();
        assert_eq!(
            s.execute_batch("SELECT * FROM ghost").unwrap_err().number,
            208
        );
        assert!(matches!(out.first(), Some(ExecOutput::ResultSet(_))));
    }
}

#[test]
fn read_statements_cannot_bypass_replication_rollback() {
    for sql in [
        "INSERT t VALUES(1); SELECT i FROM t",
        "SELECT 1 AS before_write; INSERT t VALUES(1)",
        "BEGIN TRAN; INSERT t VALUES(1); SELECT i FROM t; COMMIT",
        "BEGIN TRAN; INSERT t VALUES(1); COMMIT; SELECT i FROM t",
        "SET NOCOUNT ON; INSERT t VALUES(1); SET NOCOUNT OFF",
    ] {
        let instance = Instance::in_memory().unwrap();
        let engine = Engine::new(instance.clone());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE t(i INT)").unwrap();
        instance.set_replication_hook(Some(std::sync::Arc::new(RejectWrites(Default::default()))));
        let err = s.execute_batch(sql).unwrap_err();
        assert!(err.message.contains("quorum unavailable"), "{sql}: {err}");
        if s.trancount() > 0 {
            s.rollback_tx(None).unwrap();
        }
        let out = s.execute_batch("SELECT i FROM t").unwrap();
        let ExecOutput::ResultSet(rows) = &out[0] else {
            panic!()
        };
        assert!(rows.rows.is_empty(), "{sql}");
    }
}

#[test]
fn replay_observes_execution_mode_changes_in_statement_order() {
    for mode in [
        "NOEXEC",
        "PARSEONLY",
        "SHOWPLAN_TEXT",
        "SHOWPLAN_ALL",
        "SHOWPLAN_XML",
    ] {
        // The last SET PARSEONLY holds for the whole batch.
        let whole_batch = mode == "PARSEONLY";
        let expected: &[i32] = if whole_batch { &[1, 2] } else { &[2] };
        for rpc in [false, true] {
            let instance = Instance::in_memory().unwrap();
            let engine = Engine::new(instance.clone());
            let mut s = engine.open_session("master", "sa").unwrap();
            let ddl = "CREATE TABLE t(i INT)";
            s.execute_batch(ddl).unwrap();
            let votes = std::sync::Arc::new(Votes::default());
            instance.set_replication_hook(Some(votes.clone()));
            s.execute_batch(&format!("SET {mode} ON")).unwrap();
            let sql = format!("INSERT t VALUES(1); SET {mode} OFF; INSERT t VALUES(2)");
            if rpc {
                s.execute_rpc(RpcCall {
                    proc_name: "sp_executesql".into(),
                    proc_id: Some(10),
                    params: vec![RpcParam::simple(
                        None,
                        SqlValue::String(sql),
                        SqlType::NVarChar(None),
                        false,
                    )],
                })
                .unwrap();
            } else {
                s.execute_batch(&sql).unwrap();
            }
            let target = Engine::new(Instance::in_memory().unwrap());
            let mut follower = target.open_session("master", "sa").unwrap();
            follower.execute_batch(ddl).unwrap();
            let log = votes.0.lock().unwrap();
            assert_eq!(log.len(), 1, "{mode}");
            follower.execute_batch(&log[0].0).unwrap();
            // In the text of a call the setting ends with the text.
            if whole_batch && rpc {
                s.execute_batch("SET PARSEONLY OFF").unwrap();
            }
            for session in [&mut s, &mut follower] {
                let output = session.execute_batch("SELECT i FROM t").unwrap();
                let ExecOutput::ResultSet(rows) = &output[0] else {
                    panic!()
                };
                let found = rows.rows.iter().map(|row| row[0].clone()).collect::<Vec<_>>();
                assert_eq!(found, expected.iter().map(|n| SqlValue::Int(*n)).collect::<Vec<_>>(), "{mode} rpc={rpc}");
            }
            drop(log);
            s.execute_batch(&format!(
                "SET {mode} ON; INSERT t VALUES(3); SET {mode} OFF"
            ))
            .unwrap();
            assert_eq!(votes.0.lock().unwrap().len(), if whole_batch { 2 } else { 1 }, "{mode}");
        }
    }
}

#[test]
fn unsupported_showplan_statements_must_not_mutate_storage() {
    for mode in ["SHOWPLAN_TEXT", "SHOWPLAN_XML", "SHOWPLAN_ALL"] {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE t(i INT); INSERT t VALUES(1)")
            .unwrap();
        s.execute_batch(&format!("SET {mode} ON")).unwrap();
        assert!(s.execute_batch("DROP TABLE t").is_err());
        s.execute_batch(&format!("SET {mode} OFF")).unwrap();
        let out = s.execute_batch("SELECT i FROM t").unwrap();
        let ExecOutput::ResultSet(rows) = &out[0] else {
            panic!()
        };
        assert_eq!(rows.rows, vec![vec![SqlValue::Int(1)]]);
    }
}

fn check_boundary(requests: &[&str]) {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(instance.clone());
    let mut s = engine.open_session("master", "sa").unwrap();
    let ddl = "CREATE TABLE t(i INT)";
    s.execute_batch(ddl).unwrap();
    let votes = std::sync::Arc::new(Votes::default());
    instance.set_replication_hook(Some(votes.clone()));
    for sql in requests {
        s.execute_batch(sql).unwrap();
    }
    let log = votes.0.lock().unwrap();
    assert_eq!(log.len(), 1);
    let replica = Engine::new(Instance::in_memory().unwrap());
    let mut follower = replica.open_session("master", "sa").unwrap();
    follower.execute_batch(ddl).unwrap();
    follower.set_replay_mode(true);
    let sql = &log[0].0;
    follower
        .apply_replay_unit(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let out = follower
        .execute_batch("SELECT i FROM t ORDER BY i")
        .unwrap();
    let ExecOutput::ResultSet(rows) = &out[0] else {
        panic!()
    };
    assert_eq!(
        rows.rows,
        vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]],
        "{sql}"
    );
}

#[test]
fn replay_includes_implicit_begin() {
    check_boundary(&[
        "SET IMPLICIT_TRANSACTIONS ON",
        "BEGIN TRAN",
        "INSERT t VALUES(1)",
        "COMMIT",
        "INSERT t VALUES(2)",
        "COMMIT",
    ]);
    check_boundary(&[
        "SET IMPLICIT_TRANSACTIONS ON",
        "INSERT t VALUES(1)",
        "INSERT t VALUES(2)",
        "COMMIT",
    ]);
}

#[test]
fn replay_preserves_mode_across_transaction_requests() {
    check_boundary(&[
        "BEGIN TRAN; INSERT t VALUES(1); SET NOEXEC ON",
        "SET NOEXEC OFF",
        "INSERT t VALUES(2)",
        "COMMIT",
    ]);
}

#[test]
fn failed_replay_cannot_leave_a_prefix_or_an_open_transaction() {
    for sql in [
        "INSERT t VALUES(1); INSERT t VALUES(1); SELECT 2",
        "BEGIN TRAN; INSERT t VALUES(1); INSERT t VALUES(1); COMMIT",
        "BEGIN TRAN; INSERT t VALUES(1)",
        "INSERT t VALUES(1)\nGO\nINSERT t VALUES(1)",
    ] {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE t(i INT PRIMARY KEY)")
            .unwrap();
        s.set_replay_mode(true);
        for _ in 0..2 {
            assert!(s.apply_replay_unit(sql).is_err(), "{sql}");
            let out = s.execute_batch("SELECT i FROM t").unwrap();
            assert!(
                matches!(&out[0],ExecOutput::ResultSet(rows) if rows.rows.is_empty()),
                "{sql}: {out:?}"
            );
        }
        s.apply_replay_unit("INSERT t VALUES(1)").unwrap();
    }
}

#[test]
fn named_control_replay_preserves_quoted_and_repeated_savepoints() {
    use pockettsql_engine::IsolationLevel;
    for level in [IsolationLevel::ReadCommitted, IsolationLevel::Serializable] {
        let dir = std::env::temp_dir().join(format!("pql-named-{}-{level:?}", std::process::id()));
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut live = engine.open_session("master", "sa").unwrap();
        let ddl = "CREATE TABLE Marks(k INT PRIMARY KEY)";
        live.execute_batch(ddl).unwrap();
        engine.instance().set_wal_archive_dir(Some(dir.clone())).unwrap();
        let archive = engine.instance().wal_archiver();
        live.begin_named_tx(Some("@Root]"), Some(level)).unwrap();
        live.execute_batch("INSERT Marks VALUES (1)").unwrap();
        live.save_tx("@Ä]mark").unwrap();
        live.execute_batch("INSERT Marks VALUES (2)").unwrap();
        live.save_tx("@ä]MARK").unwrap();
        live.execute_batch("INSERT Marks VALUES (3)").unwrap();
        live.rollback_tx(Some("@Ä]mark")).unwrap();
        assert_eq!(live.rollback_tx(Some("@root]")).unwrap_err().number, 6401);
        live.commit_tx().unwrap();
        let log = archive.entries_after_seq("master", 0).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(log.len(), 1);
        let restored = Engine::new(Instance::in_memory().unwrap());
        let mut replay = restored.open_session("master", "sa").unwrap();
        replay.set_replay_mode(true);
        replay.execute_batch(ddl).unwrap();
        replay.apply_replay_unit(&log[0].sql).unwrap();
        for session in [&mut live, &mut replay] {
            assert_eq!(session.trancount(), 0);
            let iso = session.execute_batch(
                "SELECT transaction_isolation_level FROM sys.dm_exec_sessions WHERE session_id=@@SPID",
            ).unwrap();
            let expected = if level == IsolationLevel::Serializable { 4 } else { 2 };
            assert!(matches!(&iso[0], ExecOutput::ResultSet(rs)
                if rs.rows == vec![vec![SqlValue::SmallInt(expected)]]), "{iso:?}");
            let rows = session.execute_batch("SELECT k FROM Marks ORDER BY k").unwrap();
            assert!(matches!(&rows[0], ExecOutput::ResultSet(rs)
                if rs.rows == vec![vec![SqlValue::Int(1)],vec![SqlValue::Int(2)]]));
        }
    }
}

#[test]
fn committed_prefix_survives_terminal_error_in_sql_and_rpc() {
    for (rpc, explicit) in [(false, false), (false, true), (true, false), (true, true)] {
        let instance = Instance::in_memory().unwrap();
        let leader = Engine::new(instance.clone());
        let mut s = leader.open_session("master", "sa").unwrap();
        let ddl = "CREATE TABLE PrefixLog(n INT)";
        s.execute_batch(ddl).unwrap();
        let votes = std::sync::Arc::new(Votes::default());
        instance.set_replication_hook(Some(votes.clone()));
        if explicit {
            s.execute_batch("BEGIN TRAN; INSERT PrefixLog VALUES(1)").unwrap();
        }
        let body = "DECLARE @v INT = 2; /* 雪; THROW */ INSERT PrefixLog VALUES(@v);
            THROW 51001, N'ignored; INSERT PrefixLog VALUES(99)', 5;
            INSERT PrefixLog VALUES(3)";
        let err = if rpc {
            s.execute_rpc(RpcCall {
                proc_name: "sp_executesql".into(),
                proc_id: Some(10),
                params: vec![
                    RpcParam::simple(None, SqlValue::String(body.replace(" = 2", " = @p")), SqlType::NVarChar(None), false),
                    RpcParam::simple(None, SqlValue::String("@p int".into()), SqlType::NVarChar(None), false),
                    RpcParam::simple(Some("@p".into()), SqlValue::Int(2), SqlType::Int, false),
                ],
            }).unwrap_err()
        } else {
            s.execute_batch(body).unwrap_err()
        };
        assert_eq!(err.number, 51001);
        assert_eq!(s.trancount(), i32::from(explicit));
        if explicit {
            s.execute_batch("COMMIT").unwrap();
        }
        let log = votes.0.lock().unwrap();
        assert_eq!(log.len(), 1);
        let replica = Engine::new(Instance::in_memory().unwrap());
        let mut r = replica.open_session("master", "sa").unwrap();
        r.execute_batch(ddl).unwrap();
        r.set_replay_mode(true);
        r.apply_replay_unit(&log[0].0).unwrap();
        for session in [&mut s, &mut r] {
            let out = session.execute_batch("SELECT n FROM PrefixLog ORDER BY n").unwrap();
            let ExecOutput::ResultSet(rows) = &out[0] else { panic!() };
            let expected = if explicit {
                vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]]
            } else {
                vec![vec![SqlValue::Int(2)]]
            };
            assert_eq!(rows.rows, expected, "{log:?}");
        }
    }
}

#[test]
fn identity_only_votes_are_atomic_and_do_not_reapply_failed_rows() {
    for mode in ["auto", "commit", "rollback", "abort"] {
        let instance = Instance::in_memory().unwrap();
        let engine = Engine::new(instance.clone());
        let mut leader = engine.open_session("master", "sa").unwrap();
        let ddl = "CREATE TABLE t(seq INT IDENTITY(5,-2), k INT PRIMARY KEY); INSERT t(k) VALUES(10)";
        leader.execute_batch(ddl).unwrap();
        let hook = std::sync::Arc::new(Votes::default());
        instance.set_replication_hook(Some(hook.clone()));
        if mode == "abort" {
            leader.execute_batch("SET XACT_ABORT ON").unwrap();
        }
        if mode != "auto" {
            leader.begin_tx().unwrap();
        }
        leader.execute_batch("INSERT BULK t(k INT)").unwrap();
        let batch = [3, 10, 20].into_iter().map(|k| vec![SqlValue::Int(k)]).collect();
        let err = leader.execute_bulk_rows(&["k".into()], batch).unwrap_err();
        assert_eq!(err.number, 2627);
        match mode {
            "commit" => leader.commit_tx().unwrap(),
            "rollback" => leader.rollback_tx(None).unwrap(),
            _ => {}
        }
        instance.set_replication_hook(None);
        let votes = hook.0.lock().unwrap();
        assert_eq!(votes.len(), 1, "{mode}: {votes:?}");
        assert!(votes[0].1);
        let copy = Engine::new(Instance::in_memory().unwrap());
        let mut follower = copy.open_session("master", "sa").unwrap();
        follower.execute_batch(ddl).unwrap();
        follower.set_replay_mode(true);
        let receipt = [42; 32];
        assert!(follower.apply_follower_unit(&votes[0].0, Some(receipt)).unwrap(), "{mode}: {votes:?}");
        follower.verify_follower_receipt(&receipt).unwrap();
        for session in [&mut leader, &mut follower] {
            assert_eq!(session.trancount(), 0);
            session.execute_batch("INSERT t(k) VALUES(99)").unwrap();
            let result = session.execute_batch("SELECT seq FROM t ORDER BY k").unwrap();
            let ExecOutput::ResultSet(rows) = &result[0] else { panic!() };
            assert_eq!(rows.rows, [5, -1].map(|n| vec![SqlValue::Int(n)]));
        }
    }
}

#[test]
fn terminal_rollback_publishes_counter_once_without_a_second_insert() {
    for mode in ["batch", "split", "disconnect"] {
        let instance = Instance::in_memory().unwrap();
        let engine = Engine::new(instance.clone());
        let mut s = engine.open_session("master", "sa").unwrap();
        let ddl = "CREATE TABLE t(i INT IDENTITY, v INT)";
        s.execute_batch(ddl).unwrap();
        let hook = std::sync::Arc::new(Votes::default());
        instance.set_replication_hook(Some(hook.clone()));
        match mode {
            "batch" => { s.execute_batch("BEGIN TRAN; INSERT t VALUES(1); ROLLBACK").unwrap(); }
            "split" => {
                s.execute_batch("BEGIN TRAN").unwrap();
                s.execute_batch("INSERT t VALUES(1); ROLLBACK").unwrap();
            }
            _ => { s.execute_batch("BEGIN TRAN; INSERT t VALUES(1)").unwrap(); }
        }
        drop(s);
        instance.set_replication_hook(None);
        let votes = hook.0.lock().unwrap();
        assert_eq!(votes.len(), 1, "{mode}: {votes:?}");
        let copy = Engine::new(Instance::in_memory().unwrap());
        let mut r = copy.open_session("master", "sa").unwrap();
        r.execute_batch(ddl).unwrap();
        r.set_replay_mode(true);
        r.apply_replay_unit(&votes[0].0).unwrap();
        let out = r.execute_batch("INSERT t VALUES(2); SELECT i FROM t").unwrap();
        let rows = out.iter().find_map(|x| match x {
            ExecOutput::ResultSet(rs) => Some(&rs.rows),
            _ => None,
        }).unwrap();
        assert_eq!(rows, &[vec![SqlValue::Int(2)]]);
    }
}

#[test]
fn failed_follower_retry_does_not_allocate_a_second_identity() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch("CREATE TABLE t(i INT IDENTITY, v INT UNIQUE)").unwrap();
    session.set_replay_mode(true);
    for _ in 0..2 {
        for sql in [
            "INSERT t VALUES(1); INSERT t VALUES(1)",
            "BEGIN TRAN; INSERT t VALUES(1); INSERT t VALUES(1); COMMIT",
            "SET XACT_ABORT ON; BEGIN TRAN; INSERT t VALUES(1); INSERT t VALUES(1); COMMIT",
            "BEGIN TRAN; INSERT t VALUES(1)",
        ] {
            assert!(session.apply_replay_unit(sql).is_err());
        }
    }
    session.apply_replay_unit("INSERT t VALUES(2)").unwrap();
    let out = session.execute_batch("SELECT i FROM t").unwrap();
    let ExecOutput::ResultSet(rows) = &out[0] else { panic!() };
    assert_eq!(rows.rows, [vec![SqlValue::Int(1)]]);
}

#[test]
fn autocommit_errors_preserve_successful_statements_and_replay() {
    let ddl = "CREATE TABLE ledger(i INT PRIMARY KEY)";
    for (mid, number, severity, count) in [
        ("SELECT CAST('oops' AS int)", 245, 16, 1),
        ("INSERT ledger VALUES(1)", 2627, 14, 2),
    ] {
        for enabled in [false, true] {
            let dir = std::env::temp_dir().join(format!("pql-batch-{}", std::process::id()));
            let engine = Engine::new(Instance::in_memory().unwrap());
            let mut s = engine.open_session("master", "sa").unwrap();
            s.execute_batch(ddl).unwrap();
            if enabled {
                engine.instance().set_wal_archive_dir(Some(dir.clone())).unwrap();
            }
            let sql = format!("INSERT ledger VALUES(1); /* 雪; */ {mid}; INSERT ledger VALUES(2)");
            let result = s.execute_batch_stream(&sql);
            let errors: Vec<_> = result.iter().filter_map(|output| match output {
                ExecOutput::Error(e) => Some((e.number, e.severity, e.state)),
                _ => None,
            }).collect();
            assert_eq!(errors, [(number, severity, 1)]);
            assert_eq!(result.iter().filter(|o| matches!(o, ExecOutput::RowCount { count: 1, is_select: false })).count(), count);
            assert_eq!(s.trancount(), 0);
            let expected: Vec<_> = (1..=count).map(|i| vec![SqlValue::Int(i32::try_from(i).unwrap())]).collect();
            let query = "SELECT i FROM ledger ORDER BY i";
            let out = s.execute_batch(query).unwrap();
            let ExecOutput::ResultSet(rows) = &out[0] else { panic!() };
            assert_eq!(rows.rows, expected);
            if enabled {
                let replica = Engine::new(Instance::in_memory().unwrap());
                let mut r = replica.open_session("master", "sa").unwrap();
                r.execute_batch(ddl).unwrap();
                r.set_replay_mode(true);
                let entries = engine.instance().wal_archiver().entries_after_seq("master", 0).unwrap();
                assert_eq!(entries.len(), count);
                for entry in entries {
                    r.apply_replay_unit(&entry.sql).unwrap();
                }
                let out = r.execute_batch(query).unwrap();
                let ExecOutput::ResultSet(rows) = &out[0] else { panic!() };
                assert_eq!(rows.rows, expected);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }
}

#[test]
fn replay_restores_statement_inputs_after_connection_reset() {
    let ddl = "CREATE TABLE source_ids(id INT IDENTITY(41,1), n INT);
               CREATE TABLE observed(scope_id INT, global_id INT, rc INT, err INT)";
    let sql = "INSERT source_ids(n) VALUES (10),(20);
               INSERT observed VALUES(SCOPE_IDENTITY(), @@IDENTITY, @@ROWCOUNT, @@ERROR)";
    for rpc in [false, true] {
        let dir = std::env::temp_dir().join(format!("pql-input-{}-{rpc}", std::process::id()));
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(ddl).unwrap();
        engine.instance().set_wal_archive_dir(Some(dir.clone())).unwrap();
        if rpc {
            s.execute_rpc(RpcCall {
                proc_name: "sp_executesql".into(),
                proc_id: Some(10),
                params: vec![
                    RpcParam::simple(None, SqlValue::String(sql.replace("10", "@n")), SqlType::NVarChar(None), false),
                    RpcParam::simple(None, SqlValue::String("@n int".into()), SqlType::NVarChar(None), false),
                    RpcParam::simple(Some("@n".into()), SqlValue::Int(10), SqlType::Int, false),
                ],
            }).unwrap();
        } else {
            s.execute_batch(sql).unwrap();
        }
        let replica = Engine::new(Instance::in_memory().unwrap());
        let mut r = replica.open_session("master", "sa").unwrap();
        r.execute_batch(ddl).unwrap();
        let entries = engine.instance().wal_archiver().entries_after_seq("master", 0).unwrap();
        assert_eq!(entries.len(), 2);
        for entry in entries {
            let mut fresh = replica.open_session("master", "sa").unwrap();
            fresh.set_replay_mode(true);
            fresh.apply_replay_unit(&entry.sql).unwrap();
        }
        for session in [&mut s, &mut r] {
            let out = session.execute_batch("SELECT * FROM observed").unwrap();
            let ExecOutput::ResultSet(rows) = &out[0] else { panic!() };
            assert_eq!(rows.rows, vec![vec![SqlValue::Int(42), SqlValue::Int(42), SqlValue::Int(2), SqlValue::Int(0)]], "rpc={rpc}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn invalid_statement_inputs_never_apply_a_write_or_leak_into_the_next_unit() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE marks(i INT)").unwrap();
    s.set_replay_mode(true);
    for invalid in [
        "!PQL-STMT-1 [1,1,2147483648,0]\nINSERT marks VALUES(1)",
        "!PQL-STMT-1 [1,1,2,0]\nINSERT marks VALUES(2); INSERT marks VALUES(3)",
        "!PQL-STMT-1 [1,1,2,0]\nINSERT marks VALUES(4)\nGO\nINSERT marks VALUES(5)",
        "!PQL-STMT-1 [1,1,2,0]\nINSERT nonexistent VALUES(1)",
    ] {
        assert!(s.apply_follower_unit(invalid, Some([7; 32])).is_err());
        assert_eq!(s.trancount(), 0);
        assert!(s.verify_follower_receipt(&[7; 32]).is_err());
    }
    s.apply_replay_unit("INSERT marks VALUES(SCOPE_IDENTITY())").unwrap();
    assert!(s.apply_follower_unit("!PQL-STMT-1 [42,null,3,2627]\nINSERT marks VALUES(@@ERROR)", Some([8; 32])).unwrap());
    s.verify_follower_receipt(&[8; 32]).unwrap();
    let out = s.execute_batch("SELECT i FROM marks ORDER BY i").unwrap();
    let ExecOutput::ResultSet(rows) = &out[0] else { panic!() };
    assert_eq!(rows.rows, vec![vec![SqlValue::Null], vec![SqlValue::Int(2627)]]);
}

/// Run one request with and without archiving, then replay every record on
/// a fresh connection. All three databases must hold the same rows.
fn check_split(ddl: &str, sql: &str, param: Option<i32>, query: &str, entries: usize) -> Vec<Vec<SqlValue>> {
    let read = |engine: &Engine| {
        let out = engine.open_session("master", "sa").unwrap().execute_batch(query).unwrap();
        let ExecOutput::ResultSet(rows) = &out[0] else { panic!() };
        rows.rows.clone()
    };
    let run = |archive: Option<&std::path::Path>| {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(ddl).unwrap();
        if let Some(dir) = archive {
            engine.instance().set_wal_archive_dir(Some(dir.into())).unwrap();
        }
        let errors: Vec<_> = if let Some(n) = param {
            let result = s.execute_rpc(RpcCall {
                proc_name: "sp_executesql".into(),
                proc_id: Some(10),
                params: vec![
                    RpcParam::simple(None, SqlValue::String(sql.into()), SqlType::NVarChar(None), false),
                    RpcParam::simple(None, SqlValue::String("@p int".into()), SqlType::NVarChar(None), false),
                    RpcParam::simple(Some("@p".into()), SqlValue::Int(n), SqlType::Int, false),
                ],
            });
            result.err().map(|e| e.number).into_iter().collect()
        } else {
            s.execute_batch_stream(sql).into_iter().filter_map(|o| match o {
                ExecOutput::Error(e) => Some(e.number),
                _ => None,
            }).collect()
        };
        assert_eq!(s.trancount(), 0);
        drop(s);
        (engine, errors)
    };
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pql-split-{}-{id}", std::process::id()));
    let (plain, expected) = run(None);
    let (source, errors) = run(Some(&dir));
    assert_eq!(errors, expected, "{sql}");
    let rows = read(&plain);
    assert_eq!(read(&source), rows, "archiving changed the source: {sql}");
    let replica = Engine::new(Instance::in_memory().unwrap());
    replica.open_session("master", "sa").unwrap().execute_batch(ddl).unwrap();
    let log = source.instance().wal_archiver().entries_after_seq("master", 0).unwrap();
    assert_eq!(log.len(), entries, "{log:?}");
    for entry in &log {
        let mut fresh = replica.open_session("master", "sa").unwrap();
        fresh.set_replay_mode(true);
        fresh.apply_replay_unit(&entry.sql).unwrap_or_else(|e| panic!("{e}: {}", entry.sql));
    }
    assert_eq!(read(&replica), rows, "{log:?}");
    std::fs::remove_dir_all(dir).unwrap();
    rows
}

#[test]
fn archiving_keeps_autocommit_boundaries_around_variables() {
    let ddl = "CREATE TABLE ledger(i INT PRIMARY KEY)";
    let query = "SELECT i FROM ledger ORDER BY i";
    let int = |v: &[i32]| v.iter().map(|i| vec![SqlValue::Int(*i)]).collect::<Vec<_>>();
    for (sql, param, expected) in [
        ("DECLARE @n INT = 1; INSERT ledger VALUES(@n); INSERT ledger VALUES(@n); INSERT ledger VALUES(2)", None, &[1, 2][..]),
        ("DECLARE @n INT; SET @n = 1; INSERT ledger VALUES(@n); SET @n += 4; INSERT ledger VALUES(@N)", None, &[1, 5]),
        ("DECLARE @n INT; INSERT ledger VALUES(3); SELECT @n = MAX(i) + 1 FROM ledger; INSERT ledger VALUES(@n)", None, &[3, 4]),
        ("SET NOCOUNT ON; INSERT ledger VALUES(1); INSERT ledger VALUES(1); INSERT ledger VALUES(2)", None, &[1, 2]),
        ("SET XACT_ABORT ON; INSERT ledger VALUES(1); INSERT ledger VALUES(1); INSERT ledger VALUES(2)", None, &[1]),
        ("INSERT ledger VALUES(@p); SET @p = @p + 1; INSERT ledger VALUES(@p)", Some(7), &[7, 8]),
        ("DECLARE @q INT = @p * 2; INSERT ledger VALUES(@p); INSERT ledger VALUES(@q)", Some(7), &[7, 14]),
    ] {
        assert_eq!(check_split(ddl, sql, param, query, expected.len()), int(expected), "{sql}");
    }
}

#[test]
fn split_writes_restore_every_scalar_variable_type() {
    for (ty, literal) in [
        ("BIT", "1"), ("TINYINT", "255"), ("SMALLINT", "-32768"), ("INT", "-2147483648"),
        ("BIGINT", "-9223372036854775808"), ("REAL", "1.1"), ("REAL", "3.4e38"),
        ("FLOAT", "0.1"), ("FLOAT", "1e300"), ("FLOAT", "-4.9e-300"),
        ("DECIMAL(38,10)", "1234567890123456789012345678.0123456789"), ("NUMERIC(5,2)", "-999.99"),
        ("MONEY", "922337203685477.5807"), ("SMALLMONEY", "-214748.3648"),
        ("CHAR(5)", "'a''b'"), ("VARCHAR(20)", "'x@y;--'"), ("VARCHAR(MAX)", "''"),
        ("NCHAR(4)", "N'\u{96ea}'"), ("NVARCHAR(20)", "N'\u{130}\u{1f600} '"), ("NVARCHAR(20)", "NULL"),
        ("BINARY(4)", "0x01"), ("VARBINARY(8)", "0x00FF"), ("VARBINARY(MAX)", "0x"),
        ("UNIQUEIDENTIFIER", "'01020304-0506-0708-090A-0B0C0D0E0F10'"),
        ("DATE", "'0001-01-01'"), ("TIME(7)", "'23:59:59.9999999'"), ("DATETIME", "'2026-12-21T23:59:59.997'"),
        ("DATETIME", "'2026-12-21T01:02:03.003'"), ("SMALLDATETIME", "'2026-12-21T23:14:00'"),
        ("DATETIME2(7)", "'9999-12-31T23:59:59.9999999'"),
        ("DATETIMEOFFSET(7)", "'2026-12-21 23:59:59.1234567 -05:30'"),
    ] {
        let ddl = format!("CREATE TABLE vals(k INT, v {ty} NULL)");
        let sql = format!("DECLARE @v {ty} = {literal}; INSERT vals VALUES(1,@v); INSERT vals VALUES(2,@v)");
        let rows = check_split(&ddl, &sql, None, "SELECT k,v FROM vals ORDER BY k", 2);
        assert_eq!(rows.len(), 2, "{ty} {literal}");
        assert_eq!(rows[0][1].is_null(), literal == "NULL", "{ty} {literal}");
    }
}
