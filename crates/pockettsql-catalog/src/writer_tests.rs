use super::*;

fn run(
    db: &mut Connection,
    coord: &WriteCoordinator,
    epoch: &AtomicU64,
    sql: &[&str],
) -> Vec<WriteResult> {
    let mut batch = Vec::new();
    let mut replies = Vec::new();
    for statement in sql {
        let (tx, rx) = mpsc::sync_channel(1);
        batch.push(WriteRequest {
            sql: Arc::from(*statement),
            params: WriteParams::from_vec(vec![]),
            reply: WriteReply::Sync(tx),
        });
        replies.push(rx);
    }
    execute_group_commit_batch(
        db,
        &mut WriterStmtCache::new(),
        &mut batch,
        &mut Vec::new(),
        &coord.shared,
        Some(epoch),
    );
    replies.into_iter().map(|rx| rx.recv().unwrap()).collect()
}

#[test]
fn automatic_rollback_never_leaks_tail_writes() {
    use rusqlite::ErrorCode::{ConstraintViolation, DiskFull};
    for (failure, expected) in [
        ("INSERT INTO t VALUES(2,zeroblob(1000000))", DiskFull),
        (
            "INSERT OR ROLLBACK INTO t VALUES(1,NULL)",
            ConstraintViolation,
        ),
    ] {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA page_size=4096; CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB); PRAGMA max_page_count=4;").unwrap();
        let coord = WriteCoordinator::new();
        let epoch = AtomicU64::new(0);
        let results = run(
            &mut db,
            &coord,
            &epoch,
            &[
                "INSERT INTO t VALUES(1,NULL)",
                failure,
                "INSERT INTO t VALUES(3,NULL)",
            ],
        );
        assert!(results.iter().all(Result::is_err));
        assert_eq!(
            results[1].as_ref().unwrap_err().sqlite_error_code(),
            Some(expected)
        );
        assert!(db.is_autocommit());
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        assert_eq!(epoch.load(Ordering::Acquire), 0);
        assert_eq!(coord.ops_committed.load(Ordering::Acquire), 0);
        assert!(run(&mut db, &coord, &epoch, &["INSERT INTO t VALUES(3,NULL)"])[0].is_ok());
    }
}

#[test]
fn statement_abort_keeps_siblings_and_counts_only_durable_successes() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY);")
        .unwrap();
    let coord = WriteCoordinator::new();
    let epoch = AtomicU64::new(0);
    let insert = "INSERT INTO t VALUES(1)";
    let results = run(
        &mut db,
        &coord,
        &epoch,
        &[insert, insert, "INSERT INTO t VALUES(2)"],
    );
    assert!(matches!(
        results.as_slice(),
        [Ok((1, 1)), Err(_), Ok((1, 2))]
    ));
    for failed in [&[insert][..], &[insert, insert][..]] {
        assert!(
            run(&mut db, &coord, &epoch, failed)
                .iter()
                .all(Result::is_err)
        );
    }
    assert_eq!(epoch.load(Ordering::Acquire), 1);
    assert_eq!(coord.ops_committed.load(Ordering::Acquire), 2);
    assert_eq!(coord.batches_committed.load(Ordering::Acquire), 1);
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn deferred_batch_failure_rolls_back_and_releases_writer() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON; CREATE TABLE p(id INTEGER PRIMARY KEY);
        CREATE TABLE c(id INTEGER REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)",
    )
    .unwrap();
    let coord = WriteCoordinator::new();
    let epoch = AtomicU64::new(0);
    let results = run(
        &mut db,
        &coord,
        &epoch,
        &["INSERT INTO p VALUES(1)", "INSERT INTO c VALUES(2)"],
    );
    assert!(results.iter().all(Result::is_err));
    assert_eq!(epoch.load(Ordering::Acquire), 0);
    assert!(db.is_autocommit());
    let results = run(
        &mut db,
        &coord,
        &epoch,
        &["INSERT INTO p VALUES(1)", "INSERT INTO c VALUES(1)"],
    );
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(coord.ops_committed.load(Ordering::Acquire), 2);
}

#[test]
fn cached_write_rejects_missing_bindings_and_finishes_returning() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE t(v INTEGER)").unwrap();
    let mut cache = WriterStmtCache::new();
    let sql = Arc::<str>::from("INSERT INTO t VALUES (?1)");
    exec_raw_write_stmt(&db, &mut cache, &sql, &[SqliteValue::Integer(42)]).unwrap();
    let missing = exec_raw_write_stmt(&db, &mut cache, &sql, &[]);
    assert!(
        matches!(missing, Err(rusqlite::Error::InvalidParameterCount(0, 1))),
        "{missing:?}"
    );
    let sql = Arc::<str>::from("INSERT INTO t VALUES (1),(2) RETURNING v");
    let (affected, _) = exec_raw_write_stmt(&db, &mut cache, &sql, &[]).unwrap();
    assert_eq!(affected, 2);
    assert_eq!(
        db.query_row("SELECT SUM(v) FROM t", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        45
    );
}

#[test]
fn returning_cannot_hide_an_autocommit_constraint_error() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON; CREATE TABLE p(id INTEGER PRIMARY KEY);
        CREATE TABLE c(id INTEGER REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)",
    )
    .unwrap();
    let mut cache = WriterStmtCache::new();
    let sql = Arc::<str>::from("INSERT INTO c VALUES (1) RETURNING id");
    let error = exec_raw_write_stmt(&db, &mut cache, &sql, &[]).unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM c", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute("INSERT INTO p VALUES(1)", []).unwrap();
    assert_eq!(
        exec_raw_write_stmt(&db, &mut cache, &sql, &[]).unwrap().0,
        1
    );
}

#[test]
fn coordinator_drop_shuts_down_worker_and_releases_db_file() {
    let dir = std::env::temp_dir().join(format!(
        "pt-writer-drop-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir(&dir).unwrap();
    let db_path = dir.join("test.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(v INTEGER);")
            .unwrap();
    }
    let coord = Arc::new(WriteCoordinator::new());
    let weak = Arc::downgrade(&coord);
    coord
        .execute_on_shard(
            "test",
            "__main__",
            db_path.clone(),
            StorageConfig::default(),
            "INSERT INTO t VALUES (1)".into(),
            vec![],
        )
        .unwrap()
        .unwrap();
    drop(coord);
    assert!(
        weak.upgrade().is_none(),
        "WriteCoordinator leaked via Arc cycle with writer_loop"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn persistent_checkpoint_tracks_dirty_dbs_and_wraps_wal() {
    let dir = std::env::temp_dir().join(format!(
        "pt-wal-wrap-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let inst = crate::Instance::open_dir(&dir).unwrap();
    assert!(!inst.has_dirty_dbs());
    inst.create_database("waltest").unwrap();
    let rt = Arc::new(parking_lot::RwLock::new(
        crate::SessionRuntimeInfo::new("waltest", "sa"),
    ));
    let (_, conn) = inst.open_database_connection("waltest", rt).unwrap();
    conn.execute_batch("CREATE TABLE dbo__t(id INTEGER PRIMARY KEY, pad BLOB);")
        .unwrap();
    drop(conn);

    let db_path = inst.parallel_read_db_path("waltest").unwrap();
    let epoch_handle = inst.db_write_epoch_handle("waltest");
    assert!(!inst.has_dirty_dbs());

    let handle = inst
        .write_coordinator
        .get_or_spawn_handle(
            "waltest",
            "main",
            db_path.clone(),
            inst.storage_config(),
            Some(Arc::clone(&epoch_handle)),
        )
        .unwrap();

    // Write enough rows to populate WAL frames and verify has_dirty_dbs transitions.
    for i in 0..32_i64 {
        let _ = inst
            .write_coordinator
            .execute_on_shard(
                "waltest",
                "main",
                db_path.clone(),
                inst.storage_config(),
                "INSERT INTO dbo__t(id, pad) VALUES (?1, zeroblob(3500))".into(),
                vec![SqliteValue::Integer(i)],
            )
            .unwrap()
            .unwrap();
    }
    epoch_handle.fetch_add(1, Ordering::Release);
    assert!(inst.has_dirty_dbs());

    // Background PASSIVE checkpoint + writer wrap catch-up resets WAL to frame 1.
    let mut last_epochs = HashMap::new();
    let _ = inst.passive_checkpoint_dirty_dbs(&mut last_epochs);
    assert!(!inst.has_dirty_dbs());

    inst.write_coordinator.request_wal_wrap("waltest");
    let _ = inst
        .write_coordinator
        .execute_on_shard(
            "waltest",
            "main",
            db_path.clone(),
            inst.storage_config(),
            "INSERT INTO dbo__t(id, pad) VALUES (9999, zeroblob(3500))".into(),
            vec![],
        )
        .unwrap()
        .unwrap();
    // Next commit after PASSIVE catch-up wraps WAL back to frame 1.
    let _ = inst
        .write_coordinator
        .execute_on_shard(
            "waltest",
            "main",
            db_path.clone(),
            inst.storage_config(),
            "INSERT INTO dbo__t(id, pad) VALUES (10000, zeroblob(3500))".into(),
            vec![],
        )
        .unwrap()
        .unwrap();
    drop(handle);

    let check = Connection::open(&db_path).unwrap();
    let (busy, log_frames, _ckpt): (i64, i64, i64) = check
        .query_row("PRAGMA wal_checkpoint(PASSIVE);", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(busy, 0);
    assert!(
        log_frames <= 10,
        "expected WAL to wrap near frame 1 after catch-up, got {log_frames} frames"
    );
    drop(check);
    let _ = inst.checkpoint_all_dbs();
    drop(inst);
    let _ = std::fs::remove_dir_all(&dir);
}
