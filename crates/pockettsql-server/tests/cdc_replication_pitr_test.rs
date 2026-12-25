use std::net::SocketAddr;
use std::time::Duration;

use pockettsql_catalog::{FileIoPolicy, Instance};
use pockettsql_engine::Engine;
use pockettsql_server::{ClusterConfig, ServerOptions, ServerStorage, start_server_with_shutdown};
use pockettsql_tds::login7::decode_utf16le;
use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::ENCRYPT_OFF;
use pockettsql_types::ExecOutput;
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
    append_utf16(48, "cdc_replication_pitr_test", false);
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
    let l7 = build_login7("sa", "HaPass!2026", db);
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

fn parse_single_int_rows(payload: &[u8]) -> Vec<i32> {
    let mut is_intn = false;
    if let Some(mpos) = payload.iter().position(|&b| b == 0x81)
        && mpos + 9 < payload.len()
    {
        is_intn = payload[mpos + 9] == 0x26;
    }
    let mut vals = Vec::new();
    let mut i = payload.iter().position(|&b| b == 0x81).unwrap_or(0);
    while i < payload.len() {
        if payload[i] == 0xD1 {
            if is_intn {
                if i + 5 < payload.len() && payload[i + 1] == 4 {
                    vals.push(i32::from_le_bytes([
                        payload[i + 2],
                        payload[i + 3],
                        payload[i + 4],
                        payload[i + 5],
                    ]));
                    i += 6;
                    continue;
                }
            } else if i + 4 < payload.len() {
                vals.push(i32::from_le_bytes([
                    payload[i + 1],
                    payload[i + 2],
                    payload[i + 3],
                    payload[i + 4],
                ]));
                i += 5;
                continue;
            }
        }
        i += 1;
    }
    vals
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

fn collect_rows(outputs: Vec<ExecOutput>) -> Vec<Vec<String>> {
    outputs
        .into_iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .flat_map(|rs| rs.rows)
        .map(|row| row.into_iter().map(|v| v.to_display_string()).collect())
        .collect()
}

#[test]
fn change_tracking_and_cdc_e2e() {
    let inst = Instance::in_memory().unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE CtCdcDb;
         GO
         USE CtCdcDb;
         ALTER DATABASE CtCdcDb SET CHANGE_TRACKING = ON (CHANGE_RETENTION = 2 DAYS);
         CREATE TABLE dbo.Orders (Id INT PRIMARY KEY, Customer NVARCHAR(50), Amount INT);
         ALTER TABLE dbo.Orders ENABLE CHANGE_TRACKING WITH (TRACK_COLUMNS_UPDATED = ON);",
    )
    .unwrap();

    // Check sys.change_tracking_databases & sys.change_tracking_tables
    let ct_db_rows = collect_rows(
        sess.execute_batch("SELECT retention_period FROM sys.change_tracking_databases;")
            .unwrap(),
    );
    assert_eq!(ct_db_rows.len(), 1);
    let ct_tbl_rows = collect_rows(
        sess.execute_batch("SELECT is_track_columns_updated_on FROM sys.change_tracking_tables;")
            .unwrap(),
    );
    assert_eq!(ct_tbl_rows, vec![vec!["1"]]);

    // Insert, capture v1, Update, capture v2, Delete
    sess.execute_batch("INSERT INTO dbo.Orders VALUES (10, N'Alice', 100), (20, N'Bob', 200);")
        .unwrap();
    let v1_rows = collect_rows(
        sess.execute_batch("SELECT CHANGE_TRACKING_CURRENT_VERSION();")
            .unwrap(),
    );
    let v1: i64 = v1_rows[0][0].parse().unwrap();
    // A version belongs to a transaction, not to a row.
    assert_eq!(v1, 1);

    let ct0 = collect_rows(
        sess.execute_batch(
            "SELECT Id, SYS_CHANGE_OPERATION FROM CHANGETABLE(CHANGES dbo.Orders, 0) AS ct ORDER BY Id;",
        )
        .unwrap(),
    );
    assert_eq!(ct0, vec![vec!["10", "I"], vec!["20", "I"]]);

    sess.execute_batch("UPDATE dbo.Orders SET Amount = 150 WHERE Id = 10;")
        .unwrap();
    let v2: i64 = collect_rows(
        sess.execute_batch("SELECT CHANGE_TRACKING_CURRENT_VERSION();")
            .unwrap(),
    )[0][0]
        .parse()
        .unwrap();
    let ct1 = collect_rows(
        sess.execute_batch(&format!(
            "SELECT Id, SYS_CHANGE_OPERATION FROM CHANGETABLE(CHANGES dbo.Orders, {v1}) AS ct;"
        ))
        .unwrap(),
    );
    assert_eq!(ct1, vec![vec!["10", "U"]]);

    sess.execute_batch("DELETE FROM dbo.Orders WHERE Id = 20;")
        .unwrap();
    let ct2 = collect_rows(
        sess.execute_batch(&format!(
            "SELECT Id, SYS_CHANGE_OPERATION FROM CHANGETABLE(CHANGES dbo.Orders, {v2}) AS ct;"
        ))
        .unwrap(),
    );
    assert_eq!(ct2, vec![vec!["20", "D"]]);

    // Enable CDC and verify operations 2 (I), 3 (U-before), 4 (U-after), 1 (D)
    sess.execute_batch(
        "EXEC sys.sp_cdc_enable_db;
         EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'Orders', @role_name = NULL;",
    )
    .unwrap();
    let cdc_meta = collect_rows(
        sess.execute_batch("SELECT capture_instance FROM cdc.change_tables;")
            .unwrap(),
    );
    assert_eq!(cdc_meta, vec![vec!["dbo_Orders"]]);

    sess.execute_batch(
        "INSERT INTO dbo.Orders VALUES (30, N'Carol', 300);
         UPDATE dbo.Orders SET Amount = 350 WHERE Id = 30;
         DELETE FROM dbo.Orders WHERE Id = 30;",
    )
    .unwrap();

    let all_with_old = collect_rows(
        sess.execute_batch(
            "DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn(N'dbo_Orders');
             DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
             SELECT __$operation, Id, Amount
             FROM cdc.fn_cdc_get_all_changes_dbo_Orders(@from, @to, N'all update old') AS c;",
        )
        .unwrap(),
    );
    assert_eq!(
        all_with_old,
        vec![
            vec!["2", "30", "300"],
            vec!["3", "30", "300"],
            vec!["4", "30", "350"],
            vec!["1", "30", "350"],
        ]
    );

    let net_ops = collect_rows(
        sess.execute_batch(
            "DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn(N'dbo_Orders');
             DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
             SELECT __$operation, Id, Amount
             FROM cdc.fn_cdc_get_all_changes_dbo_Orders(@from, @to, N'all') AS c;",
        )
        .unwrap(),
    );
    assert_eq!(
        net_ops,
        vec![
            vec!["2", "30", "300"],
            vec!["4", "30", "350"],
            vec!["1", "30", "350"],
        ]
    );
}

#[test]
fn wal_archive_and_pitr_stopat_e2e() {
    let base = std::env::temp_dir().join(format!("pockettsql_pitr_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let data_dir = base.join("data");
    let archive_dir = base.join("wal_archive");
    let bak_file = base.join("pitr_base.bak");
    std::fs::create_dir_all(&base).unwrap();

    let inst = Instance::open_dir(&data_dir).unwrap();
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(base.clone()),
        bulk_dir: None,
    });
    inst.set_wal_archive_dir(Some(archive_dir.clone())).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE PitrDb;
         GO
         USE PitrDb;
         CREATE TABLE dbo.Ledger (Id INT PRIMARY KEY, Note NVARCHAR(50));
         INSERT INTO dbo.Ledger VALUES (1, N'Base');",
    )
    .unwrap();
    sess.execute_batch(&format!(
        "BACKUP DATABASE PitrDb TO DISK = '{}';",
        bak_file.display()
    ))
    .unwrap();

    std::thread::sleep(Duration::from_millis(30));
    sess.execute_batch("INSERT INTO dbo.Ledger VALUES (2, N'KeepAfterBackup');")
        .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let stop_ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    std::thread::sleep(Duration::from_millis(30));

    // Disaster after stop_ts
    sess.execute_batch(
        "INSERT INTO dbo.Ledger VALUES (3, N'AfterDisaster');
         DELETE FROM dbo.Ledger WHERE Id = 1;",
    )
    .unwrap();

    sess.execute_batch(&format!(
        "USE master;
         RESTORE DATABASE PitrDb FROM DISK = '{}' WITH REPLACE, STOPAT = '{stop_ts}';
         USE PitrDb;",
        bak_file.display()
    ))
    .unwrap();

    let rows = collect_rows(
        sess.execute_batch("SELECT Id, Note FROM dbo.Ledger ORDER BY Id;")
            .unwrap(),
    );
    assert_eq!(
        rows,
        vec![vec!["1", "Base"], vec!["2", "KeepAfterBackup"]]
    );

    // Even a torn tail outside the requested time range must fail before REPLACE.
    sess.execute_batch("USE master;").unwrap();
    let path = archive_dir.join("wal_archive.jsonl");
    let mut archive = std::fs::read(&path).unwrap();
    archive.extend_from_slice(b"{");
    std::fs::write(path, archive).unwrap();
    let err = sess.execute_batch(&format!(
        "RESTORE DATABASE PitrDb FROM DISK = '{}' WITH REPLACE, STOPAT = '{stop_ts}';",
        bak_file.display()
    )).unwrap_err();
    assert!(err.to_string().contains("WAL archive"), "{err}");
    let mut reader = eng.open_session("PitrDb", "sa").unwrap();
    assert_eq!(collect_rows(reader.execute_batch(
        "SELECT Id, Note FROM dbo.Ledger ORDER BY Id;"
    ).unwrap()), rows);

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn raft_3_node_ha_replication_read_replica_and_failover() {
    let base = std::env::temp_dir().join(format!("pockettsql_raft_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    // Reserve 3 loopback Raft ports before launching cluster nodes.
    let mut rep_addrs: Vec<SocketAddr> = Vec::new();
    let mut bound_listeners = Vec::new();
    for _ in 0..3 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        rep_addrs.push(l.local_addr().unwrap());
        bound_listeners.push(l);
    }
    drop(bound_listeners);

    struct NodeHandle {
        id: u64,
        tds_addr: SocketAddr,
        health_addr: SocketAddr,
        shutdown_tx: tokio::sync::watch::Sender<bool>,
        join: tokio::task::JoinHandle<()>,
    }

    let mut nodes = Vec::new();
    for idx in 0..3 {
        let node_id = (idx + 1) as u64;
        let peers: Vec<(u64, SocketAddr)> = rep_addrs
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != idx)
            .map(|(j, &a)| ((j + 1) as u64, a))
            .collect();
        let (stx, srx) = tokio::sync::watch::channel(false);
        let (tds_addr, health_opt, join) = start_server_with_shutdown(
            ServerOptions {
                addr: "127.0.0.1:0".parse().unwrap(),
                storage: ServerStorage::Directory(base.join(format!("node_{node_id}"))),
                health_port: Some(0),
                sa_password: Some("HaPass!2026".into()),
                wal_checkpoint_interval: None,
                cluster: Some(ClusterConfig {
                    node_id,
                    listen_addr: rep_addrs[idx],
                    peers,
                    state_dir: None,
                }),
                ..Default::default()
            },
            srx,
        )
        .await
        .unwrap();
        nodes.push(NodeHandle {
            id: node_id,
            tds_addr,
            health_addr: health_opt.unwrap(),
            shutdown_tx: stx,
            join,
        });
    }

    // Wait for initial leader election (up to 4s).
    let mut leader_idx = None;
    for _ in 0..80 {
        for (i, n) in nodes.iter().enumerate() {
            let body = http_get(n.health_addr, "/healthz").await;
            if body.contains("\"cluster_is_leader\":true") {
                leader_idx = Some(i);
                break;
            }
        }
        if leader_idx.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let l_idx = leader_idx.expect("expected 3-node Raft cluster to elect a leader");

    // 1. Write to leader -> succeeds and replicates to both followers.
    let mut leader_conn = tds_connect_plain(nodes[l_idx].tds_addr, "master").await;
    let w1 = exec_sql(
        &mut leader_conn,
        "CREATE DATABASE HaDb;
         GO
         USE HaDb;
         CREATE TABLE dbo.HaItems (Id INT PRIMARY KEY, Val INT);
         INSERT INTO dbo.HaItems VALUES (1, 100), (2, 200);",
    )
    .await;
    assert!(extract_errors(&w1).is_empty(), "leader write error: {:?}", extract_errors(&w1));
    drop(leader_conn);

    // 2. Verify BOTH followers allow read-only SELECT seeing replicated data, and reject writes with Msg 3906.
    // Note: Raft commits on quorum (2/3); the remaining follower catches up asynchronously on the next heartbeat.
    for (i, n) in nodes.iter().enumerate() {
        if i == l_idx {
            continue;
        }
        for _ in 0..80 {
            let h = http_get(n.health_addr, "/healthz").await;
            if h.contains("\"HaDb\"") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut f_conn = tds_connect_plain(n.tds_addr, "HaDb").await;
        let mut sel_resp = Vec::new();
        for _ in 0..80 {
            sel_resp = exec_sql(&mut f_conn, "SELECT Val FROM dbo.HaItems ORDER BY Id;").await;
            if extract_errors(&sel_resp).is_empty() && parse_single_int_rows(&sel_resp) == vec![100, 200] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(extract_errors(&sel_resp).is_empty(), "follower read error: {:?}", extract_errors(&sel_resp));
        assert_eq!(parse_single_int_rows(&sel_resp), vec![100, 200], "node {} did not see replicated rows", n.id);

        let rej_resp = exec_sql(&mut f_conn, "INSERT INTO dbo.HaItems VALUES (3, 300);").await;
        let errs = extract_errors(&rej_resp);
        assert!(
            errs.iter().any(|(num, _)| *num == 3906),
            "expected Msg 3906 read-only error on follower node {}, got {errs:?}",
            n.id
        );
    }

    // 3. Shut down current leader and verify automatic failover among remaining 2 nodes.
    let old_leader = nodes.remove(l_idx);
    let _ = old_leader.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), old_leader.join).await;

    let mut new_leader_idx = None;
    for _ in 0..200 {
        for (i, n) in nodes.iter().enumerate() {
            let body = http_get(n.health_addr, "/healthz").await;
            if body.contains("\"cluster_is_leader\":true") {
                new_leader_idx = Some(i);
                break;
            }
        }
        if new_leader_idx.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let nl_idx = new_leader_idx.expect("expected surviving Raft nodes to elect a new leader");
    let f2_idx = if nl_idx == 0 { 1 } else { 0 };

    let mut new_leader_conn = tds_connect_plain(nodes[nl_idx].tds_addr, "HaDb").await;
    let w2 = exec_sql(&mut new_leader_conn, "INSERT INTO dbo.HaItems VALUES (3, 300);").await;
    assert!(extract_errors(&w2).is_empty(), "post-failover write error: {:?}", extract_errors(&w2));
    drop(new_leader_conn);

    let mut surviving_follower = tds_connect_plain(nodes[f2_idx].tds_addr, "HaDb").await;
    let mut f2_sel = Vec::new();
    for _ in 0..80 {
        f2_sel = exec_sql(&mut surviving_follower, "SELECT Val FROM dbo.HaItems ORDER BY Id;").await;
        if extract_errors(&f2_sel).is_empty() && parse_single_int_rows(&f2_sel) == vec![100, 200, 300] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(parse_single_int_rows(&f2_sel), vec![100, 200, 300]);
    drop(surviving_follower);

    for n in nodes {
        let _ = n.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), n.join).await;
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn raft_persistent_state_and_install_snapshot_catchup() {
    let base = std::env::temp_dir().join(format!("pockettsql_raft_snap_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let mut rep_addrs = Vec::new();
    let mut reserved = Vec::new();
    for _ in 0..3 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        rep_addrs.push(l.local_addr().unwrap());
        reserved.push(l);
    }
    drop(reserved);

    let start_node = |idx: usize| {
        let node_id = (idx + 1) as u64;
        let peers: Vec<(u64, SocketAddr)> = rep_addrs
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != idx)
            .map(|(j, &a)| ((j + 1) as u64, a))
            .collect();
        let dir = base.join(format!("n{node_id}"));
        let rep_addr = rep_addrs[idx];
        async move {
            let (stx, srx) = tokio::sync::watch::channel(false);
            let (tds, health_opt, join) = start_server_with_shutdown(
                ServerOptions {
                    addr: "127.0.0.1:0".parse().unwrap(),
                    storage: ServerStorage::Directory(dir),
                    health_port: Some(0),
                    sa_password: Some("HaPass!2026".into()),
                    wal_checkpoint_interval: None,
                    cluster: Some(ClusterConfig {
                        node_id,
                        listen_addr: rep_addr,
                        peers,
                        state_dir: None,
                    }),
                    ..Default::default()
                },
                srx,
            )
            .await
            .unwrap();
            (tds, health_opt.unwrap(), stx, join)
        }
    };

    // Start only nodes 1 & 2 (majority quorum = 2 of 3).
    let n1 = start_node(0).await;
    let n2 = start_node(1).await;

    let mut leader = None;
    for _ in 0..80 {
        for (i, n) in [&n1, &n2].iter().enumerate() {
            if http_get(n.1, "/healthz").await.contains("\"cluster_is_leader\":true") {
                leader = Some(i);
                break;
            }
        }
        if leader.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let li = leader.expect("2 of 3 nodes should elect a leader");
    let (l_tds, l_health) = if li == 0 { (n1.0, n1.1) } else { (n2.0, n2.1) };

    let mut lc = tds_connect_plain(l_tds, "master").await;
    let setup = exec_sql(
        &mut lc,
        "CREATE DATABASE SnapDb; GO USE SnapDb;
         CREATE TABLE dbo.SnapItems (Id INT PRIMARY KEY, Val INT);
         INSERT INTO dbo.SnapItems VALUES (1, 10), (2, 20), (3, 30);",
    )
    .await;
    assert!(extract_errors(&setup).is_empty(), "{:?}", extract_errors(&setup));

    // Compact leader log to snapshot, then write row 4 after snapshot_index.
    let compact_resp = http_get(l_health, "/cluster/compact").await;
    assert!(compact_resp.contains("\"ok\":true"), "compact failed: {compact_resp}");
    let w_post = exec_sql(&mut lc, "INSERT INTO dbo.SnapItems VALUES (4, 40);").await;
    assert!(extract_errors(&w_post).is_empty(), "post-compact write failed: {:?}", extract_errors(&w_post));
    drop(lc);

    // Shut down both nodes cleanly, then restart both and verify persisted Raft state reloads.
    let _ = n1.2.send(true);
    let _ = n2.2.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), n1.3).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), n2.3).await;

    let n1_re = start_node(0).await;
    let n2_re = start_node(1).await;
    let n3_fresh = start_node(2).await;

    // Wait for re-election and full InstallSnapshot + post-snapshot replication to fresh node 3.
    let mut synced = false;
    for _ in 0..400 {
        let h3 = http_get(n3_fresh.1, "/healthz").await;
        if h3.contains("\"databases\":[") && h3.contains("\"SnapDb\"") {
            let mut c3 = tds_connect_plain(n3_fresh.0, "SnapDb").await;
            let sel = exec_sql(&mut c3, "SELECT Val FROM dbo.SnapItems ORDER BY Id;").await;
            if extract_errors(&sel).is_empty() && parse_single_int_rows(&sel) == vec![10, 20, 30, 40]
            {
                synced = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(synced, "fresh node 3 did not catch up via InstallSnapshot + AppendEntries");

    // Verify persisted term & commit_index loaded cleanly on restarted nodes.
    let h1_re = http_get(n1_re.1, "/healthz").await;
    assert!(!h1_re.contains("\"cluster_commit_index\":0"), "commit_index lost across restart: {h1_re}");

    for (_, _, stx, join) in [n1_re, n2_re, n3_fresh] {
        let _ = stx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), join).await;
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn rpc_sp_executesql_pitr_stopat_e2e() {
    use pockettsql_engine::{RpcCall, RpcParam};
    use pockettsql_types::{SqlType, SqlValue};

    let base = std::env::temp_dir().join(format!("pockettsql_rpc_pitr_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let data_dir = base.join("data");
    let archive_dir = base.join("wal_archive");
    let bak_file = base.join("rpc_pitr.bak");
    std::fs::create_dir_all(&base).unwrap();

    let inst = Instance::open_dir(&data_dir).unwrap();
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(base.clone()),
        bulk_dir: None,
    });
    inst.set_wal_archive_dir(Some(archive_dir)).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE RpcPitrDb; GO USE RpcPitrDb;
         CREATE TABLE dbo.Entries (Id INT PRIMARY KEY, Title NVARCHAR(50));
         CREATE TYPE dbo.EntryRows AS TABLE (Seq INT IDENTITY, Id INT, Title NVARCHAR(50));",
    )
    .unwrap();
    sess.execute_batch(&format!("BACKUP DATABASE RpcPitrDb TO DISK = '{}';", bak_file.display()))
        .unwrap();
    std::thread::sleep(Duration::from_millis(25));

    // Execute parameterized RPC write (sp_executesql style) -> archived to WAL.
    sess.execute_rpc(RpcCall {
        proc_name: "sp_executesql".into(),
        proc_id: Some(10),
        params: vec![
            RpcParam::simple(
                None,
                SqlValue::String("INSERT INTO dbo.Entries VALUES (@id, @t);".into()),
                SqlType::NVarChar(None),
                false,
            ),
            RpcParam::simple(
                None,
                SqlValue::String("@id INT, @t NVARCHAR(50)".into()),
                SqlType::NVarChar(None),
                false,
            ),
            RpcParam::simple(Some("@id".into()), SqlValue::Int(1), SqlType::Int, false),
            RpcParam::simple(
                Some("@t".into()),
                SqlValue::String("KeptViaRpc".into()),
                SqlType::NVarChar(Some(50)),
                false,
            ),
        ],
    })
    .unwrap();

    // A client sends no column names and no value for the identity column.
    let mut rows = RpcParam::simple(Some("@rows".into()), SqlValue::Null, SqlType::NVarChar(None), false);
    rows.tvp_type = Some("dbo.EntryRows".into());
    rows.tvp_cols = vec![(String::new(), SqlType::Int), (String::new(), SqlType::Int), (String::new(), SqlType::NVarChar(Some(50)))];
    rows.tvp_rows = Some(vec![
        vec![SqlValue::Null, SqlValue::Int(10), SqlValue::String("It's a row".into())],
        vec![SqlValue::Null, SqlValue::Int(11), SqlValue::Null],
    ]);
    sess.execute_rpc(RpcCall {
        proc_name: "sp_executesql".into(),
        proc_id: Some(10),
        params: vec![
            RpcParam::simple(None, SqlValue::String("INSERT dbo.Entries SELECT Id + Seq, Title FROM @rows;".into()), SqlType::NVarChar(None), false),
            RpcParam::simple(None, SqlValue::String("@rows dbo.EntryRows READONLY".into()), SqlType::NVarChar(None), false),
            rows,
        ],
    })
    .unwrap();
    std::thread::sleep(Duration::from_millis(25));
    let stop_ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    std::thread::sleep(Duration::from_millis(25));

    // Disaster RPC write after stop_ts
    sess.execute_rpc(RpcCall {
        proc_name: "sp_executesql".into(),
        proc_id: Some(10),
        params: vec![
            RpcParam::simple(
                None,
                SqlValue::String("INSERT INTO dbo.Entries VALUES (@id, @t);".into()),
                SqlType::NVarChar(None),
                false,
            ),
            RpcParam::simple(
                None,
                SqlValue::String("@id INT, @t NVARCHAR(50)".into()),
                SqlType::NVarChar(None),
                false,
            ),
            RpcParam::simple(Some("@id".into()), SqlValue::Int(2), SqlType::Int, false),
            RpcParam::simple(
                Some("@t".into()),
                SqlValue::String("AfterStopAt".into()),
                SqlType::NVarChar(Some(50)),
                false,
            ),
        ],
    })
    .unwrap();

    sess.execute_batch(&format!(
        "USE master;
         RESTORE DATABASE RpcPitrDb FROM DISK = '{}' WITH REPLACE, STOPAT = '{stop_ts}';
         USE RpcPitrDb;",
        bak_file.display()
    ))
    .unwrap();

    let rows = collect_rows(
        sess.execute_batch("SELECT Id, Title FROM dbo.Entries ORDER BY Id;")
            .unwrap(),
    );
    assert_eq!(rows, vec![vec!["1", "KeptViaRpc"], vec!["11", "It's a row"], vec!["13", "NULL"]]);
    let _ = std::fs::remove_dir_all(&base);
}
