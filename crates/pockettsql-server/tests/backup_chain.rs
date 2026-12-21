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

#[test]
fn norecovery_survives_restart_until_explicit_recovery() {
    let dir = std::env::temp_dir().join(format!("pql-norecovery-{}", std::process::id()));
    let open = || {
        let inst = Instance::open_dir(dir.join("data")).unwrap();
        inst.set_file_io_policy(FileIoPolicy {
            allow_file_io: true,
            backup_dir: Some(dir.clone()),
            bulk_dir: None,
        });
        Engine::new(inst)
    };
    {
        let engine = open();
        let mut admin = engine.open_session("master", "sa").unwrap();
        admin.execute_batch("CREATE DATABASE Pending").unwrap();
        engine
            .instance()
            .backup_database("Pending", "pending.bak")
            .unwrap();
        admin
            .execute_batch(
                "RESTORE DATABASE Pending FROM DISK='pending.bak' WITH REPLACE, NORECOVERY",
            )
            .unwrap();
    }
    {
        let engine = open();
        assert_eq!(
            engine.open_session("Pending", "sa").err().unwrap().number,
            927
        );
        let mut admin = engine.open_session("master", "sa").unwrap();
        admin
            .execute_batch("RESTORE DATABASE Pending WITH RECOVERY")
            .unwrap();
    }
    open().open_session("Pending", "sa").unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn interrupted_log_cannot_be_exposed_by_restart_or_recovery_only() {
    let dir = std::env::temp_dir().join(format!("pql-interrupted-{}", std::process::id()));
    let open = || {
        let inst = Instance::open_dir(dir.join("data")).unwrap();
        inst.set_file_io_policy(FileIoPolicy {
            allow_file_io: true,
            backup_dir: Some(dir.clone()),
            bulk_dir: None,
        });
        inst.set_wal_archive_dir(Some(dir.join("archive"))).unwrap();
        Engine::new(inst)
    };
    let restore = "RESTORE DATABASE Broken FROM DISK='full.bak' WITH REPLACE";
    {
        let engine = open();
        let mut admin = engine.open_session("master", "sa").unwrap();
        admin.execute_batch("CREATE DATABASE Broken").unwrap();
        let inst = engine.instance();
        inst.backup_database("Broken", "full.bak").unwrap();
        let wal = inst.wal_archiver();
        wal.append("Broken", "CREATE TABLE Partial(id INT)")
            .unwrap();
        wal.append("Broken", "INSERT Missing VALUES(1)").unwrap();
        inst.backup_log("Broken", "broken.trn").unwrap();
        admin
            .execute_batch(&format!("{restore}, NORECOVERY"))
            .unwrap();
        assert!(
            admin
                .execute_batch("RESTORE LOG Broken FROM DISK='broken.trn' WITH RECOVERY")
                .is_err()
        );
    }
    {
        let engine = open();
        let mut admin = engine.open_session("master", "sa").unwrap();
        assert!(
            admin
                .execute_batch("RESTORE DATABASE Broken WITH RECOVERY")
                .is_err()
        );
        assert_eq!(
            engine.open_session("Broken", "sa").err().unwrap().number,
            927
        );
        admin.execute_batch(restore).unwrap();
        let mut db = engine.open_session("Broken", "sa").unwrap();
        assert!(db.execute_batch("SELECT * FROM Partial").is_err());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn active_sessions_and_attached_databases_exclude_restore() {
    let dir = std::env::temp_dir().join(format!("pql-exclusive-{}", std::process::id()));
    let inst = Instance::open_dir(dir.join("data")).unwrap();
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(dir.clone()),
        bulk_dir: None,
    });
    let engine = Engine::new(inst.clone());
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin.execute_batch("CREATE DATABASE ActiveDb").unwrap();
    let mut client = engine.open_session("activedb", "sa").unwrap();
    client.execute_batch("CREATE TABLE t(i INT)").unwrap();
    inst.backup_database("ActiveDb", "base.bak").unwrap();
    client.execute_batch("INSERT t VALUES(7)").unwrap();
    let restore = "RESTORE DATABASE ActiveDb FROM DISK='base.bak' WITH REPLACE, NORECOVERY";
    let err = admin.execute_batch(restore).unwrap_err();
    assert_eq!((err.number, err.severity), (3101, 16));
    assert!(!inst.is_database_restoring("ActiveDb"));
    let result = client.execute_batch("SELECT i FROM t").unwrap();
    let ExecOutput::ResultSet(set) = &result[0] else {
        panic!()
    };
    assert_eq!(set.rows, vec![vec![SqlValue::Int(7)]]);
    client.execute_batch("USE master").unwrap();
    client
        .execute_batch("SELECT i FROM ActiveDb.dbo.t")
        .unwrap();
    assert_eq!(admin.execute_batch(restore).unwrap_err().number, 3101);
    client.reset_connection(false).unwrap();
    assert_eq!(admin.execute_batch(restore).unwrap_err().number, 3101);
    drop(client);
    admin.execute_batch(restore).unwrap();
    assert_eq!(
        admin
            .execute_batch("SELECT i FROM ActiveDb.dbo.t")
            .unwrap_err()
            .number,
        927
    );
    assert_eq!(admin.execute_batch("USE ActiveDb").unwrap_err().number, 927);
    admin
        .execute_batch("RESTORE DATABASE ActiveDb WITH RECOVERY")
        .unwrap();
    admin.execute_batch("USE ActiveDb").unwrap();
    let result = admin.execute_batch("SELECT i FROM t").unwrap();
    let ExecOutput::ResultSet(set) = &result[0] else {
        panic!()
    };
    assert!(set.rows.is_empty());
    drop((admin, engine, inst));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn single_file_snapshots_never_publish_or_restore_partial_filegroups() {
    let dir = std::env::temp_dir().join(format!("pql-partial-{}", std::process::id()));
    let inst = Instance::open_dir(dir.join("data")).unwrap();
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(dir.clone()),
        bulk_dir: None,
    });
    let engine = Engine::new(inst.clone());
    inst.create_database("Reports").unwrap();
    let mut writer = engine.open_session("Reports", "sa").unwrap();
    writer
        .execute_batch("CREATE TABLE Summary(i INT); INSERT Summary VALUES(42)")
        .unwrap();
    inst.backup_database("Reports", "safe.bak").unwrap();
    let good = fs::read(dir.join("safe.bak")).unwrap();
    writer
        .execute_batch("CREATE TABLE Details(i INT) ON Archive; INSERT Details VALUES(12)")
        .unwrap();
    drop(writer);
    assert!(inst.backup_database("Reports", "safe.bak").is_err());
    assert_eq!(fs::read(dir.join("safe.bak")).unwrap(), good);

    // Reproduce the former VACUUM main-only format with valid backup metadata.
    let legacy = dir.join("partial.bak");
    fs::write(&legacy, good).unwrap();
    let db = rusqlite::Connection::open(&legacy).unwrap();
    assert_eq!(
        db.execute("UPDATE __sys_tables SET filegroup='Archive'", [])
            .unwrap(),
        1
    );
    drop(db);
    assert!(
        inst.restore_database("Missing", "partial.bak", false)
            .is_err()
    );
    assert!(inst.resolve_database_name("Missing").unwrap().is_none());
    assert!(
        inst.restore_database("Reports", "partial.bak", true)
            .is_err()
    );
    let mut reader = engine.open_session("Reports", "sa").unwrap();
    let results = reader.execute_batch("SELECT i FROM Details").unwrap();
    let ExecOutput::ResultSet(rows) = &results[0] else {
        panic!()
    };
    assert_eq!(rows.rows, vec![vec![SqlValue::Int(12)]]);
    drop(reader);
    drop(engine);
    drop(inst);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replication_snapshots_respect_restore_exclusivity_and_storage_boundaries() {
    let dir = std::env::temp_dir().join(format!("pql-replica-{}", std::process::id()));
    let source = Instance::open_dir(&dir).unwrap();
    source.create_database("Data").unwrap();
    let engine = Engine::new(source.clone());
    let mut writer = engine.open_session("Data", "sa").unwrap();
    writer
        .execute_batch("CREATE TABLE t(i INT); INSERT t VALUES(7)")
        .unwrap();
    let snapshots = source.export_user_db_snapshots().unwrap();
    let bytes = &snapshots[0].1;
    let target = Instance::in_memory().unwrap();
    assert!(
        target
            .restore_user_db_snapshot_bytes("master", bytes)
            .is_err()
    );
    target
        .restore_user_db_snapshot_bytes("Copy", bytes)
        .unwrap();
    let replica = Engine::new(target.clone());
    let mut reader = replica.open_session("Copy", "sa").unwrap();
    assert_eq!(
        target
            .restore_user_db_snapshot_bytes("Copy", bytes)
            .unwrap_err()
            .number,
        3101
    );
    let results = reader.execute_batch("SELECT i FROM t").unwrap();
    let ExecOutput::ResultSet(rows) = &results[0] else {
        panic!()
    };
    assert_eq!(rows.rows, vec![vec![SqlValue::Int(7)]]);
    writer
        .execute_batch("CREATE TABLE More(i INT) ON Archive")
        .unwrap();
    assert!(source.export_user_db_snapshots().is_err());
    drop(writer);
    drop(engine);
    drop(source);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replay_never_advances_past_failed_or_unfinished_batches() {
    for (case, sql) in [
        ("switch", "USE master; INSERT guard_table VALUES(1)"),
        ("open", "BEGIN TRAN; INSERT t VALUES(1)"),
        (
            "error",
            "INSERT t VALUES(1); INSERT t VALUES(1); SELECT 2 AS later_result",
        ),
    ] {
        for log in [true, false] {
            let dir = std::env::temp_dir()
                .join(format!("pql-replay-{}-{case}-{log}", std::process::id()));
            let inst = Instance::open_dir(dir.join("data")).unwrap();
            inst.set_file_io_policy(FileIoPolicy {
                allow_file_io: true,
                backup_dir: Some(dir.clone()),
                bulk_dir: None,
            });
            inst.set_wal_archive_dir(Some(dir.join("wal"))).unwrap();
            let engine = Engine::new(inst.clone());
            inst.create_database("Snapshot").unwrap();
            let mut s = engine.open_session("Snapshot", "sa").unwrap();
            s.execute_batch("CREATE TABLE t(i INT PRIMARY KEY)")
                .unwrap();
            drop(s);
            inst.backup_database("Snapshot", "base.bak").unwrap();
            inst.wal_archiver().append("Snapshot", sql).unwrap();
            let mut admin = engine.open_session("master", "sa").unwrap();
            admin
                .execute_batch("CREATE TABLE guard_table(i INT)")
                .unwrap();
            let restore = "RESTORE DATABASE Snapshot FROM DISK='base.bak' WITH REPLACE";
            let result = if log {
                inst.backup_log("Snapshot", "log.trn").unwrap();
                admin
                    .execute_batch(&format!("{restore}, NORECOVERY"))
                    .unwrap();
                admin.execute_batch("RESTORE LOG Snapshot FROM DISK='log.trn' WITH RECOVERY")
            } else {
                admin.execute_batch(&format!("{restore}, STOPAT='2099-01-01 00:00:00'"))
            };
            assert!(result.is_err(), "{case} log={log} {result:?}");
            let check = admin.execute_batch("SELECT i FROM guard_table").unwrap();
            assert!(matches!(&check[0],ExecOutput::ResultSet(rows) if rows.rows.is_empty()));
            assert_eq!(
                engine.open_session("Snapshot", "sa").err().unwrap().number,
                927
            );
            assert!(
                admin
                    .execute_batch("RESTORE DATABASE Snapshot WITH RECOVERY")
                    .is_err()
            );
            drop((admin, engine, inst));
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[test]
fn restore_does_not_inherit_skipped_execution_from_a_previous_writer() {
    let dir = std::env::temp_dir().join(format!("pql-writers-{}", std::process::id()));
    let inst = Instance::open_dir(dir.join("data")).unwrap();
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(dir.clone()),
        bulk_dir: None,
    });
    inst.set_wal_archive_dir(Some(dir.join("wal"))).unwrap();
    let engine = Engine::new(inst.clone());
    inst.create_database("Data").unwrap();
    let mut a = engine.open_session("Data", "sa").unwrap();
    let mut b = engine.open_session("Data", "sa").unwrap();
    a.execute_batch("CREATE TABLE t(i INT)").unwrap();
    inst.backup_database("Data", "base.bak").unwrap();
    a.execute_batch("INSERT t VALUES(1); SET NOEXEC ON")
        .unwrap();
    b.execute_batch("INSERT t VALUES(2)").unwrap();
    drop((a, b));
    inst.backup_log("Data", "log.trn").unwrap();
    let mut admin = engine.open_session("master", "sa").unwrap();
    admin
        .execute_batch("RESTORE DATABASE Data FROM DISK='base.bak' WITH REPLACE,NORECOVERY")
        .unwrap();
    admin
        .execute_batch("RESTORE LOG Data FROM DISK='log.trn' WITH RECOVERY")
        .unwrap();
    let mut reader = engine.open_session("Data", "sa").unwrap();
    let output = reader.execute_batch("SELECT i FROM t ORDER BY i").unwrap();
    let ExecOutput::ResultSet(rows) = &output[0] else {
        panic!()
    };
    assert_eq!(
        rows.rows,
        vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]]
    );
    drop((reader, admin, engine, inst));
    fs::remove_dir_all(dir).unwrap();
}
