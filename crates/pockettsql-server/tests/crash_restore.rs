use pockettsql_catalog::{FileIoPolicy, Instance};
use pockettsql_engine::Engine;
use std::path::Path;
use std::time::{Duration, Instant};

fn open(root: &Path) -> std::sync::Arc<Engine> {
    let inst = Instance::open_dir(root.join("data")).unwrap();
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(root.into()),
        bulk_dir: None,
    });
    inst.set_wal_archive_dir(Some(root.join("archive")))
        .unwrap();
    Engine::new(inst)
}

#[test]
fn kill_during_log_replay_keeps_the_target_offline() {
    const CHILD: &str = "POCKETTSQL_RESTORE_CHILD_DIR";
    const FULL: &str = "RESTORE DATABASE CrashDb FROM DISK='base.bak' WITH REPLACE";
    if let Some(root) = std::env::var_os(CHILD) {
        let engine = open(Path::new(&root));
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE DATABASE CrashDb").unwrap();
        let inst = engine.instance();
        inst.backup_database("CrashDb", "base.bak").unwrap();
        let archive = inst.wal_archiver();
        let first = archive
            .append("CrashDb", "CREATE TABLE Partial(id INT)")
            .unwrap();
        archive
            .append(
                "CrashDb",
                "WAITFOR DELAY '00:00:45'; INSERT Partial VALUES(1)",
            )
            .unwrap();
        inst.backup_log("CrashDb", "tail.trn").unwrap();
        s.execute_batch(&format!("{FULL}, NORECOVERY")).unwrap();
        std::fs::write(Path::new(&root).join("seq"), first.to_string()).unwrap();
        std::fs::rename(Path::new(&root).join("seq"), Path::new(&root).join("ready")).unwrap();
        s.execute_batch("RESTORE LOG CrashDb FROM DISK='tail.trn' WITH RECOVERY")
            .unwrap();
        panic!("child finished before interruption");
    }
    let root = std::env::temp_dir().join(format!("pql-crash-restore-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "kill_during_log_replay_keeps_the_target_offline",
            "--nocapture",
        ])
        .env(CHILD, &root)
        .spawn()
        .unwrap();
    let start = Instant::now();
    let mut observed = false;
    while start.elapsed() < Duration::from_secs(30) {
        assert!(child.try_wait().unwrap().is_none(), "replay child exited");
        if root.join("ready").exists() {
            let db = rusqlite::Connection::open_with_flags(
                root.join("data/crashdb.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let seq: i64 = db
                .query_row(
                    "SELECT archive_seq FROM __sys_restore_position WHERE id=1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if seq.to_string() == std::fs::read_to_string(root.join("ready")).unwrap() {
                observed = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success());
    assert!(observed, "no durable replay prefix observed");
    {
        let engine = open(&root);
        let mut s = engine.open_session("master", "sa").unwrap();
        assert_eq!(
            engine.open_session("CrashDb", "sa").err().unwrap().number,
            927
        );
        assert!(
            s.execute_batch("RESTORE DATABASE CrashDb WITH RECOVERY")
                .is_err()
        );
        s.execute_batch(FULL).unwrap();
        let mut r = engine.open_session("CrashDb", "sa").unwrap();
        assert!(r.execute_batch("SELECT * FROM Partial").is_err());
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn abrupt_exit_preserves_only_completed_transaction_boundaries() {
    use pockettsql_types::{ExecOutput, SqlValue};
    const ROOT: &str = "POCKETTSQL_TX_EXIT_CHILD_DIR";
    const PHASE: &str = "POCKETTSQL_TX_EXIT_PHASE";
    const EXIT: i32 = 83;
    if let Some(root) = std::env::var_os(ROOT) {
        let engine = open(Path::new(&root));
        let mut admin = engine.open_session("master", "sa").unwrap();
        admin.execute_batch("CREATE DATABASE ExitDb").unwrap();
        let mut s = engine.open_session("ExitDb", "sa").unwrap();
        s.execute_batch("CREATE TABLE ledger(id int PRIMARY KEY); INSERT ledger VALUES(1)")
            .unwrap();
        s.begin_tx().unwrap();
        s.execute_batch("INSERT ledger VALUES(2)").unwrap();
        s.save_tx("before_nested").unwrap();
        s.begin_tx().unwrap();
        s.execute_batch("INSERT ledger VALUES(3)").unwrap();
        s.commit_tx().unwrap();
        let phase = std::env::var(PHASE).unwrap();
        if phase != "nested" {
            s.rollback_tx(Some("before_nested")).unwrap();
            s.execute_batch("INSERT ledger VALUES(4)").unwrap();
            match phase.as_str() {
                "commit" => s.commit_tx().unwrap(),
                "rollback" => s.rollback_tx(None).unwrap(),
                "savepoint" => (),
                _ => unreachable!(),
            }
        }
        // Bypass Session::drop, the connection destructor and the normal
        // shutdown checkpoint. The parent must recover the on-disk state.
        std::process::exit(EXIT);
    }

    for phase in ["nested", "savepoint", "rollback", "commit"] {
        let root = std::env::temp_dir().join(format!("pql-tx-exit-{}-{phase}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "abrupt_exit_preserves_only_completed_transaction_boundaries",
            ])
            .env(ROOT, &root)
            .env(PHASE, phase)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(EXIT), "{phase}");
        {
            let engine = open(&root);
            let mut s = engine.open_session("ExitDb", "sa").unwrap();
            let result = s
                .execute_batch("SELECT id FROM ledger ORDER BY id")
                .unwrap();
            let ExecOutput::ResultSet(rows) = &result[0] else {
                panic!("missing ledger")
            };
            let expected = if phase == "commit" {
                vec![1, 2, 4]
            } else {
                vec![1]
            };
            assert_eq!(
                rows.rows,
                expected
                    .into_iter()
                    .map(|id| vec![SqlValue::Int(id)])
                    .collect::<Vec<_>>(),
                "{phase}"
            );
            let archive = engine
                .instance()
                .wal_archiver()
                .entries_after_seq("ExitDb", 0)
                .unwrap();
            assert_eq!(
                archive.len(),
                if phase == "commit" { 2 } else { 1 },
                "{phase}: {archive:?}"
            );
            let follower = Engine::new(Instance::in_memory().unwrap());
            let mut replay = follower.open_session("master", "sa").unwrap();
            replay.set_replay_mode(true);
            for entry in archive {
                replay.apply_replay_unit(&entry.sql).unwrap();
            }
            assert_eq!(replay.trancount(), 0);
            let restored = replay
                .execute_batch("SELECT id FROM ledger ORDER BY id")
                .unwrap();
            let ExecOutput::ResultSet(copy) = &restored[0] else {
                panic!("missing replay ledger")
            };
            assert_eq!(copy.rows, rows.rows, "{phase}");
            s.execute_batch("INSERT ledger VALUES(3)").unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
