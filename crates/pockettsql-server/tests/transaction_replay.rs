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
                s.execute_rpc(RpcCall {
                    proc_name: "sp_executesql".into(),
                    proc_id: Some(10),
                    params: vec![RpcParam::simple(
                        None,
                        SqlValue::String(sql.into()),
                        SqlType::NVarChar(None),
                        false,
                    )],
                })
                .unwrap();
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
