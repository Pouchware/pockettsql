use pockettsql_catalog::{FileIoPolicy, Instance};
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlValue};
use std::fs;

#[test]
fn full_snapshot_and_overlapping_logs_replay_each_row_once() {
    for mode in ["logs", "same_ms", "bad_meta"] {
        let dir = std::env::temp_dir().join(format!("pql-chain-{}-{mode}", std::process::id()));
        let inst = Instance::open_dir(dir.join("data")).unwrap();
        inst.set_file_io_policy(FileIoPolicy {
            allow_file_io: true,
            backup_dir: Some(dir.clone()),
            bulk_dir: None,
        });
        inst.set_wal_archive_dir(Some(dir.join("wal"))).unwrap();
        let engine = Engine::new(inst.clone());
        let mut admin = engine.open_session("master", "sa").unwrap();
        admin.execute_batch("CREATE DATABASE ChainDb").unwrap();
        let mut writer = engine.open_session("ChainDb", "sa").unwrap();
        writer
            .execute_batch("CREATE TABLE t(i INT); INSERT t VALUES(1)")
            .unwrap();
        inst.backup_database("ChainDb", "base.bak").unwrap();
        writer.execute_batch("INSERT t VALUES(2)").unwrap();
        inst.backup_log("ChainDb", "first.trn").unwrap();
        writer.execute_batch("INSERT t VALUES(3)").unwrap();
        inst.backup_log("ChainDb", "second.trn").unwrap();
        drop(writer);
        let full = "RESTORE DATABASE ChainDb FROM DISK = 'base.bak' WITH REPLACE";
        match mode {
            "logs" => {
                admin.execute_batch(&format!("{full}, NORECOVERY")).unwrap();
                let second = "RESTORE LOG ChainDb FROM DISK = 'second.trn' WITH RECOVERY";
                assert!(admin.execute_batch(second).is_err(), "missing first log");
                let first = "RESTORE LOG ChainDb FROM DISK = 'first.trn' WITH NORECOVERY";
                admin.execute_batch(first).unwrap();
                admin.execute_batch(first).unwrap();
                admin.execute_batch(second).unwrap();
            }
            "same_ms" => {
                let ts = inst.wal_archiver().entries_after_seq("ChainDb", 0).unwrap()[1].ts_utc_ms;
                let db = rusqlite::Connection::open(dir.join("base.bak")).unwrap();
                db.execute("UPDATE __sys_backup_meta SET backup_ts_utc_ms=?1", [ts])
                    .unwrap();
                drop(db);
                admin
                    .execute_batch(&format!("{full}, STOPAT = '2099-01-01 00:00:00'"))
                    .unwrap();
            }
            _ => {
                let db = rusqlite::Connection::open(dir.join("base.bak")).unwrap();
                db.execute("DELETE FROM __sys_backup_meta", []).unwrap();
                drop(db);
                assert!(admin.execute_batch(full).is_err());
            }
        }
        let mut reader = engine.open_session("ChainDb", "sa").unwrap();
        let result = reader.execute_batch("SELECT i FROM t ORDER BY i").unwrap();
        let ExecOutput::ResultSet(set) = &result[0] else {
            panic!()
        };
        assert_eq!(
            set.rows,
            vec![
                vec![SqlValue::Int(1)],
                vec![SqlValue::Int(2)],
                vec![SqlValue::Int(3)]
            ],
            "{mode}"
        );
        drop((reader, admin, engine, inst));
        fs::remove_dir_all(dir).unwrap();
    }
}
