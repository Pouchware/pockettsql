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

#[test]
fn catalog_perf_invariants_schema_lookaside_boot_and_shared_mmap() {
    use crate::instance::Instance;
    use std::time::Instant;

    let dir = std::env::temp_dir().join(format!(
        "pockettsql_perf_metrics_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let t0 = Instant::now();
    let inst = Instance::open_dir(&dir).unwrap();
    inst.set_sa_password(Some("StrongPass!123".into()));
    let fresh_boot = t0.elapsed();

    // Lazy msdb: not initialized at boot.
    assert!(!inst.has_msdb_initialized());
    assert!(!dir.join("msdb.db").exists());
    // refresh_principals_cache must not bump catalog version from 1 -> 2 at boot.
    assert_eq!(inst.db_catalog_version(), 1);

    // Per-boot HMAC-SHA256 SA auth + fast empty-logins skip.
    let t_auth = Instant::now();
    for _ in 0..100 {
        inst.verify_login("sa", "StrongPass!123").unwrap();
    }
    let sa_auth_100 = t_auth.elapsed();
    assert!(inst.verify_login("sa", "WrongPass").is_err());

    let rt = Arc::new(parking_lot::RwLock::new(
        crate::functions::SessionRuntimeInfo::default(),
    ));

    // Create a user DB and seed a few pages so mmap has non-zero size.
    inst.create_database("appdb").unwrap();
    {
        let (_, c) = inst
            .open_database_connection("appdb", Arc::clone(&rt))
            .unwrap();
        c.execute_batch(
            "CREATE TABLE dbo__t(id INTEGER PRIMARY KEY, pad BLOB);
             INSERT INTO dbo__t VALUES (1, zeroblob(16384));",
        )
        .unwrap();
    }
    let _ = inst.checkpoint_all_dbs();

    // Measure reopened cold-start latency (PRAGMA user_version fast path).
    drop(inst);
    let t_reopen = Instant::now();
    let inst = Instance::open_dir(&dir).unwrap();
    inst.set_sa_password(Some("StrongPass!123".into()));
    let reopen_boot = t_reopen.elapsed();
    assert!(!inst.has_msdb_initialized());
    assert_eq!(inst.db_catalog_version(), 1);

    // Open 8 concurrent reader connections and inspect SQLite per-conn memory + shared mmap.
    let mut conns = Vec::new();
    #[cfg(unix)]
    let mut maps_after_first = 0usize;
    #[cfg_attr(not(unix), allow(unused_variables))]
    for i in 0..8 {
        let (_, c) = inst
            .open_database_connection("appdb", Arc::clone(&rt))
            .unwrap();
        let _: i64 = c
            .query_row("SELECT COUNT(*) FROM dbo__t", [], |r| r.get(0))
            .unwrap();
        conns.push(c);
        #[cfg(unix)]
        if i == 0 {
            maps_after_first = crate::shared_mmap_vfs::active_shared_mapping_count();
        }
    }

    let mut schema_used: i32 = 0;
    let mut schema_hi: i32 = 0;
    let mut lookaside_used: i32 = 0;
    let mut lookaside_hi: i32 = 0;
    let mut cache_used: i32 = 0;
    let mut cache_hi: i32 = 0;
    unsafe {
        let raw = conns[0].handle();
        rusqlite::ffi::sqlite3_db_status(
            raw,
            rusqlite::ffi::SQLITE_DBSTATUS_SCHEMA_USED,
            &mut schema_used,
            &mut schema_hi,
            0,
        );
        rusqlite::ffi::sqlite3_db_status(
            raw,
            rusqlite::ffi::SQLITE_DBSTATUS_LOOKASIDE_USED,
            &mut lookaside_used,
            &mut lookaside_hi,
            0,
        );
        rusqlite::ffi::sqlite3_db_status(
            raw,
            rusqlite::ffi::SQLITE_DBSTATUS_CACHE_USED,
            &mut cache_used,
            &mut cache_hi,
            0,
        );
    }
    // Baseline before on-demand views was ~936 KiB schema_used per connection.
    assert!(
        schema_used < 300_000,
        "expected SCHEMA_USED < 300 KiB with on-demand views, got {schema_used} bytes"
    );
    // Lookaside buffer tuned to 16 KiB (256 B x 64 slots); with SQLite's
    // TWOSIZE_LOOKASIDE (128 B small slots), a 16 KiB buffer holds <= 128 slots
    // (compared to ~120 KiB / ~500-960 slots by default).
    assert!(
        lookaside_hi <= 128,
        "expected lookaside highwater <= 128 slots (16 KiB cap), got {lookaside_hi}"
    );

    #[cfg(unix)]
    let shared_maps = crate::shared_mmap_vfs::active_shared_mapping_count();
    #[cfg(not(unix))]
    let shared_maps = 0usize;
    #[cfg(unix)]
    assert!(
        maps_after_first >= 1 && shared_maps <= maps_after_first,
        "expected 8 concurrent readers on appdb to share 1 ReadOnlyMmap entry \
         (after 1st: {maps_after_first}, after 8th: {shared_maps})"
    );

    // Exercise on-demand view materialization + lazy spt_values ("P" rows computed on the fly).
    let spt_vtab = crate::schema::spt_values().0;
    crate::schema::ensure_catalog_view(&conns[0], spt_vtab).unwrap();
    let spt_count: i64 = conns[0]
        .query_row(&format!("SELECT COUNT(*) FROM {spt_vtab}"), [], |r| r.get(0))
        .unwrap();
    assert!(spt_count > 2048);

    eprintln!(
        "[METRICS] fresh_boot={:.2}ms reopen_boot={:.2}ms sa_auth_avg={:.2}us \
         schema_used={}B lookaside_slots_hi={} cache_used={}B \
         shared_mmap_entries={} spt_rows={}",
        fresh_boot.as_secs_f64() * 1e3,
        reopen_boot.as_secs_f64() * 1e3,
        sa_auth_100.as_secs_f64() * 1e6 / 100.0,
        schema_used,
        lookaside_hi,
        cache_used,
        shared_maps,
        spt_count,
    );

    drop(conns);
    drop(inst);
    let _ = std::fs::remove_dir_all(&dir);
}
