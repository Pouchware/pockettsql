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
