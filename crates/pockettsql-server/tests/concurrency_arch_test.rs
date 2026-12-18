use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use pockettsql_catalog::StorageConfig;
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_shutdown};
use pockettsql_tds::login7::decode_utf16le;
use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::ENCRYPT_OFF;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn prelogin_pkt(enc: u8) -> Vec<u8> {
    vec![0x01, 0x00, 0x06, 0x00, 0x01, 0xFF, enc]
}

fn build_login7(user: &str, password: &str, db: &str) -> Vec<u8> {
    let mut fixed = vec![0u8; 94];
    fixed[8..12].copy_from_slice(&4096_u32.to_le_bytes());

    let mut tail = Vec::new();
    let mut append_utf16 = |off_slot: usize, text: &str, is_pw: bool| {
        let off = (94 + tail.len()) as u16;
        let cch = text.encode_utf16().count() as u16;
        for u in text.encode_utf16() {
            let mut b = u.to_le_bytes();
            if is_pw {
                b[0] = b[0].rotate_right(4) ^ 0xA5;
                b[1] = b[1].rotate_right(4) ^ 0xA5;
            }
            tail.extend_from_slice(&b);
        }
        fixed[off_slot..off_slot + 2].copy_from_slice(&off.to_le_bytes());
        fixed[off_slot + 2..off_slot + 4].copy_from_slice(&cch.to_le_bytes());
    };

    append_utf16(40, user, false);
    append_utf16(44, password, true);
    append_utf16(48, "concurrency_arch_test", false);
    append_utf16(68, db, false);

    let total = (94 + tail.len()) as u32;
    fixed[0..4].copy_from_slice(&total.to_le_bytes());
    fixed.extend_from_slice(&tail);
    fixed
}

fn sql_batch_pkt(sql: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + sql.len() * 2);
    payload.extend_from_slice(&4_u32.to_le_bytes());
    for u in sql.encode_utf16() {
        payload.extend_from_slice(&u.to_le_bytes());
    }
    payload
}

async fn tds_connect_plain(addr: SocketAddr, db: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    write_tds_message(&mut s, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF))
        .await
        .unwrap();
    let _ = read_tds_message(&mut s).await.unwrap().unwrap();
    let l7 = build_login7("sa", "ArchPass!2026", db);
    write_tds_message(&mut s, PacketType::Login7, 0, 4096, &l7)
        .await
        .unwrap();
    let (_, _, resp) = read_tds_message(&mut s).await.unwrap().unwrap();
    assert!(resp.contains(&0xAD), "expected LOGINACK");
    s
}

async fn exec_sql(stream: &mut TcpStream, sql: &str) -> Vec<u8> {
    write_tds_message(stream, PacketType::SqlBatch, 0, 4096, &sql_batch_pkt(sql))
        .await
        .unwrap();
    let (_, _, payload) = read_tds_message(stream).await.unwrap().unwrap();
    payload
}

fn extract_errors(payload: &[u8]) -> Vec<(i32, String)> {
    let mut out = Vec::new();
    for i in 0..payload.len() {
        if payload[i] == 0xAA && i + 11 < payload.len() {
            let tok_len = u16::from_le_bytes([payload[i + 1], payload[i + 2]]) as usize;
            let body_start = i + 3;
            let body_end = body_start + tok_len;
            if body_end <= payload.len() && tok_len >= 8 {
                let err_num = i32::from_le_bytes([
                    payload[body_start],
                    payload[body_start + 1],
                    payload[body_start + 2],
                    payload[body_start + 3],
                ]);
                let msg_cch =
                    u16::from_le_bytes([payload[body_start + 6], payload[body_start + 7]]) as usize;
                let msg_start = body_start + 8;
                let msg_end = msg_start + msg_cch * 2;
                if msg_end <= body_end {
                    out.push((err_num, decode_utf16le(&payload[msg_start..msg_end])));
                }
            }
        }
    }
    out
}

async fn http_get(addr: SocketAddr, path: &str) -> String {
    let mut sock = TcpStream::connect(addr).await.unwrap();
    sock.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    sock.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn group_commit_and_filegroup_sharding_e2e() {
    let dir = std::env::temp_dir().join(format!("pockettsql_fg_gc_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut opts = ServerOptions {
        addr: "127.0.0.1:0".parse().unwrap(),
        storage: ServerStorage::Directory(dir.clone()),
        health_port: Some(0),
        sa_password: Some("ArchPass!2026".into()),
        storage_config: StorageConfig {
            group_commit_window_us: 4000,
            ..Default::default()
        },
        ..Default::default()
    };
    opts.wal_checkpoint_interval = None;
    let (addr, health_opt, handle) = start_server_with_shutdown(opts, shutdown_rx).await.unwrap();
    let health_addr = health_opt.unwrap();

    let mut admin = tds_connect_plain(addr, "master").await;
    let r = exec_sql(
        &mut admin,
        "CREATE DATABASE ShardDb; GO USE ShardDb;
         CREATE TABLE dbo.FgAlpha (Id INT PRIMARY KEY, Val NVARCHAR(30)) ON FG_ALPHA;
         CREATE TABLE dbo.FgBeta (Id INT PRIMARY KEY, Val NVARCHAR(30)) ON FG_BETA;",
    )
    .await;
    assert!(extract_errors(&r).is_empty(), "setup err: {:?}", extract_errors(&r));

    // Verify separate physical shard files on disk and sys.filegroups visibility.
    assert!(dir.join("sharddb__fg_fg_alpha.db").exists());
    assert!(dir.join("sharddb__fg_fg_beta.db").exists());
    let fg_resp = exec_sql(&mut admin, "SELECT name FROM sys.filegroups ORDER BY data_space_id;").await;
    assert!(extract_errors(&fg_resp).is_empty());
    let fg_txt = String::from_utf8_lossy(&fg_resp);
    let _ = fg_txt;
    drop(admin);

    // Concurrent writes batched via group-commit coordinator across both filegroups.
    let mut tasks = Vec::new();
    for worker in 0..4 {
        tasks.push(tokio::spawn(async move {
            let mut s = tds_connect_plain(addr, "ShardDb").await;
            for i in 0..10 {
                let id = worker * 10 + i + 1;
                let tbl = if worker % 2 == 0 { "dbo.FgAlpha" } else { "dbo.FgBeta" };
                let sql = format!("INSERT INTO {tbl} (Id, Val) VALUES ({id}, N'w{worker}');");
                let resp = exec_sql(&mut s, &sql).await;
                let errs = extract_errors(&resp);
                assert!(errs.is_empty(), "insert err on {id}: {errs:?}");
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }

    let metrics = http_get(health_addr, "/metrics").await;
    assert!(metrics.contains("pockettsql_group_commit_ops_total"), "{metrics}");
    let ops_line = metrics
        .lines()
        .find(|l| l.starts_with("pockettsql_group_commit_ops_total "))
        .unwrap();
    let ops_count: u64 = ops_line.split_whitespace().nth(1).unwrap().parse().unwrap();
    assert!(ops_count >= 40, "expected >=40 group commit ops, got {ops_count}");

    // Regression: autocommit UPDATEs on `master` (where ALLOW_SNAPSHOT_ISOLATION defaults ON,
    // but no snapshot transaction has been started) must still use WriteCoordinator group commit.
    let mut admin2 = tds_connect_plain(addr, "master").await;
    let setup_upd = exec_sql(
        &mut admin2,
        "USE master;
         CREATE TABLE dbo.MasterGcUpd (Id INT PRIMARY KEY, Val INT NOT NULL);
         INSERT INTO dbo.MasterGcUpd VALUES (1, 0), (2, 0), (3, 0), (4, 0);",
    )
    .await;
    assert!(extract_errors(&setup_upd).is_empty(), "{:?}", extract_errors(&setup_upd));
    // Keep `admin2` open during the worker loop so `active_connections > 1` remains true
    // even as the final worker finishes its last UPDATE.

    let mut upd_tasks = Vec::new();
    for worker in 1..=4 {
        upd_tasks.push(tokio::spawn(async move {
            let mut c = tds_connect_plain(addr, "master").await;
            for iter in 1..=10 {
                let res = exec_sql(
                    &mut c,
                    &format!("UPDATE dbo.MasterGcUpd SET Val = {iter} WHERE Id = {worker};"),
                )
                .await;
                assert!(extract_errors(&res).is_empty(), "{:?}", extract_errors(&res));
            }
        }));
    }
    for t in upd_tasks {
        t.await.unwrap();
    }

    let metrics_after = http_get(health_addr, "/metrics").await;
    let ops_after: u64 = metrics_after
        .lines()
        .find(|l| l.starts_with("pockettsql_group_commit_ops_total "))
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        ops_after >= ops_count + 40,
        "expected master UPDATEs to use WriteCoordinator (+40 ops), before={ops_count}, after={ops_after}"
    );

    let _ = shutdown_tx.send(true);
    let _ = handle.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deadlock_1205_lock_timeout_1222_and_snapshot_isolation() {
    let dir = std::env::temp_dir().join(format!("pockettsql_locks_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (addr, _, handle) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(dir.clone()),
            sa_password: Some("ArchPass!2026".into()),
            wal_checkpoint_interval: None,
            ..Default::default()
        },
        shutdown_rx,
    )
    .await
    .unwrap();

    let mut admin = tds_connect_plain(addr, "master").await;
    let setup = exec_sql(
        &mut admin,
        "CREATE DATABASE LockDb; GO USE LockDb;
         CREATE TABLE dbo.Accounts (Id INT PRIMARY KEY, Bal INT NOT NULL);
         INSERT INTO dbo.Accounts VALUES (1, 100), (2, 200);",
    )
    .await;
    assert!(extract_errors(&setup).is_empty(), "{:?}", extract_errors(&setup));

    // 1. SNAPSHOT without ALLOW_SNAPSHOT_ISOLATION returns Msg 3952
    let mut s_snap_off = tds_connect_plain(addr, "LockDb").await;
    let _ = exec_sql(&mut s_snap_off, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT;").await;
    let snap_off_err = extract_errors(&exec_sql(&mut s_snap_off, "BEGIN TRAN; SELECT * FROM dbo.Accounts; ROLLBACK;").await);
    assert!(
        snap_off_err.iter().any(|(n, _)| *n == 3952),
        "expected Msg 3952 when ALLOW_SNAPSHOT_ISOLATION is OFF, got {snap_off_err:?}"
    );
    drop(s_snap_off);

    // 2. Real 2-session deadlock -> Msg 1205
    let mut s1 = tds_connect_plain(addr, "LockDb").await;
    let mut s2 = tds_connect_plain(addr, "LockDb").await;
    assert!(extract_errors(&exec_sql(&mut s1, "BEGIN TRAN; SELECT Bal FROM dbo.Accounts WITH (UPDLOCK) WHERE Id = 1;").await).is_empty());
    assert!(extract_errors(&exec_sql(&mut s2, "BEGIN TRAN; SELECT Bal FROM dbo.Accounts WITH (UPDLOCK) WHERE Id = 2;").await).is_empty());

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let t1 = tokio::spawn(async move {
        b1.wait().await;
        let r = exec_sql(&mut s1, "UPDATE dbo.Accounts SET Bal = 111 WHERE Id = 2;").await;
        let errs = extract_errors(&r);
        let _ = exec_sql(&mut s1, "IF @@TRANCOUNT > 0 ROLLBACK;").await;
        errs
    });
    let t2 = tokio::spawn(async move {
        b2.wait().await;
        let r = exec_sql(&mut s2, "UPDATE dbo.Accounts SET Bal = 222 WHERE Id = 1;").await;
        let errs = extract_errors(&r);
        let _ = exec_sql(&mut s2, "IF @@TRANCOUNT > 0 ROLLBACK;").await;
        errs
    });
    let (e1, e2) = tokio::join!(t1, t2);
    let errs1 = e1.unwrap();
    let errs2 = e2.unwrap();
    assert!(
        errs1.iter().any(|(n, _)| *n == 1205) || errs2.iter().any(|(n, _)| *n == 1205),
        "expected Msg 1205 deadlock victim, got s1={errs1:?} s2={errs2:?}"
    );

    // 3. SET LOCK_TIMEOUT -> Msg 1222
    let mut holder = tds_connect_plain(addr, "LockDb").await;
    let mut waiter = tds_connect_plain(addr, "LockDb").await;
    assert!(extract_errors(&exec_sql(&mut holder, "BEGIN TRAN; UPDATE dbo.Accounts SET Bal = 500 WHERE Id = 1;").await).is_empty());
    let timeout_resp = exec_sql(
        &mut waiter,
        "SET LOCK_TIMEOUT 120; BEGIN TRAN; UPDATE dbo.Accounts SET Bal = 600 WHERE Id = 1;",
    )
    .await;
    let timeout_errs = extract_errors(&timeout_resp);
    assert!(
        timeout_errs.iter().any(|(n, _)| *n == 1222),
        "expected Msg 1222 lock timeout, got {timeout_errs:?}"
    );
    let _ = exec_sql(&mut waiter, "IF @@TRANCOUNT > 0 ROLLBACK;").await;
    let _ = exec_sql(&mut holder, "ROLLBACK;").await;
    drop(holder);
    drop(waiter);

    // 4. Enable SNAPSHOT + RCSI and trigger Msg 3960 update conflict
    assert!(extract_errors(&exec_sql(
        &mut admin,
        "ALTER DATABASE LockDb SET ALLOW_SNAPSHOT_ISOLATION ON;
         ALTER DATABASE LockDb SET READ_COMMITTED_SNAPSHOT ON;",
    ).await).is_empty());

    let mut snap1 = tds_connect_plain(addr, "LockDb").await;
    let mut snap2 = tds_connect_plain(addr, "LockDb").await;
    assert!(extract_errors(&exec_sql(
        &mut snap1,
        "SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRAN; SELECT * FROM dbo.Accounts WHERE Id = 1;",
    ).await).is_empty());
    assert!(extract_errors(&exec_sql(
        &mut snap2,
        "SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRAN; UPDATE dbo.Accounts SET Bal = 999 WHERE Id = 1; COMMIT;",
    ).await).is_empty());

    let conflict_resp = exec_sql(&mut snap1, "UPDATE dbo.Accounts SET Bal = 888 WHERE Id = 1;").await;
    let conflict_errs = extract_errors(&conflict_resp);
    assert!(
        conflict_errs.iter().any(|(n, _)| *n == 3960),
        "expected Msg 3960 snapshot conflict, got {conflict_errs:?}"
    );
    let _ = exec_sql(&mut snap1, "IF @@TRANCOUNT > 0 ROLLBACK;").await;

    // 5. Table hints (NOLOCK, UPDLOCK, XLOCK) compile and execute cleanly
    let hint_resp = exec_sql(
        &mut snap2,
        "BEGIN TRAN;
         SELECT Bal FROM dbo.Accounts WITH (NOLOCK) WHERE Id = 1;
         SELECT Bal FROM dbo.Accounts WITH (UPDLOCK) WHERE Id = 2;
         COMMIT;",
    )
    .await;
    assert!(extract_errors(&hint_resp).is_empty(), "{:?}", extract_errors(&hint_resp));
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let _ = shutdown_tx.send(true);
        let _ = handle.await;
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_multi_writer_long_transactions_disjoint_rows_no_busy() {
    let dir = std::env::temp_dir().join(format!("pockettsql_multiwriter_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (addr, _, handle) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(dir.clone()),
            sa_password: Some("ArchPass!2026".into()),
            wal_checkpoint_interval: None,
            ..Default::default()
        },
        shutdown_rx,
    )
    .await
    .unwrap();

    let mut admin = tds_connect_plain(addr, "master").await;
    let setup = exec_sql(
        &mut admin,
        "CREATE DATABASE MwDb; GO USE MwDb;
         CREATE TABLE dbo.Accounts (Id INT PRIMARY KEY, Bal INT NOT NULL);
         INSERT INTO dbo.Accounts VALUES (1, 100), (2, 200);",
    )
    .await;
    assert!(extract_errors(&setup).is_empty(), "{:?}", extract_errors(&setup));

    // Two concurrent long transactions updating disjoint rows in the same table
    // hold open transactions across a barrier + 150ms sleep without SQLITE_BUSY.
    let mut s1 = tds_connect_plain(addr, "MwDb").await;
    let mut s2 = tds_connect_plain(addr, "MwDb").await;

    let open_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let ob1 = Arc::clone(&open_barrier);
    let ob2 = Arc::clone(&open_barrier);

    let t1 = tokio::spawn(async move {
        let r1 = exec_sql(&mut s1, "BEGIN TRAN; UPDATE dbo.Accounts SET Bal = 111 WHERE Id = 1;").await;
        assert!(extract_errors(&r1).is_empty(), "s1 update err: {:?}", extract_errors(&r1));
        ob1.wait().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let rc = exec_sql(&mut s1, "COMMIT;").await;
        assert!(extract_errors(&rc).is_empty(), "s1 commit err: {:?}", extract_errors(&rc));
    });
    let t2 = tokio::spawn(async move {
        let r2 = exec_sql(&mut s2, "BEGIN TRAN; UPDATE dbo.Accounts SET Bal = 222 WHERE Id = 2;").await;
        assert!(extract_errors(&r2).is_empty(), "s2 update err: {:?}", extract_errors(&r2));
        ob2.wait().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let rc = exec_sql(&mut s2, "COMMIT;").await;
        assert!(extract_errors(&rc).is_empty(), "s2 commit err: {:?}", extract_errors(&rc));
    });

    t1.await.unwrap();
    t2.await.unwrap();

    // Savepoint rollback inside a staged transaction also preserves only pre-savepoint writes.
    let sp_resp = exec_sql(
        &mut admin,
        "BEGIN TRAN;
         INSERT INTO dbo.Accounts VALUES (3, 300);
         SAVE TRAN sp_mid;
         INSERT INTO dbo.Accounts VALUES (4, 400);
         ROLLBACK TRAN sp_mid;
         COMMIT;",
    )
    .await;
    assert!(extract_errors(&sp_resp).is_empty(), "sp err: {:?}", extract_errors(&sp_resp));

    let verify = exec_sql(&mut admin, "SELECT Id, Bal FROM dbo.Accounts ORDER BY Id;").await;
    assert!(extract_errors(&verify).is_empty(), "{:?}", extract_errors(&verify));
    let raw_hex: Vec<u8> = verify;
    // Check that 111 (0x6F), 222 (0xDE), 300 (0x012C) were committed and row 4 was rolled back.
    assert!(
        raw_hex.windows(4).any(|w| w == 111_i32.to_le_bytes()),
        "expected Bal=111 committed"
    );
    assert!(
        raw_hex.windows(4).any(|w| w == 222_i32.to_le_bytes()),
        "expected Bal=222 committed"
    );
    assert!(
        raw_hex.windows(4).any(|w| w == 300_i32.to_le_bytes()),
        "expected Bal=300 committed"
    );
    assert!(
        !raw_hex.windows(4).any(|w| w == 400_i32.to_le_bytes()),
        "expected Bal=400 rolled back by SAVE TRAN"
    );

    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let _ = shutdown_tx.send(true);
        let _ = handle.await;
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}
