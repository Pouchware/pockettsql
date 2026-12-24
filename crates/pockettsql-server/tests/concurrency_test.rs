use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_options};
use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::ENCRYPT_NOT_SUP;
use pockettsql_tds::{TdsClient, TdsClientConfig, TdsEncryptMode};
use pockettsql_types::SqlServerVersion;
use pockettsql_types::{ExecOutput, SqlValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_sessions_directory_wal_and_healthcheck() {
    let dir = std::env::temp_dir().join(format!("pockettsql_conc_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let inst = Instance::open_dir(&dir).unwrap();
    let engine = Engine::new(inst);

    {
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(
            r#"
            CREATE TABLE dbo.ConcItems (Id INT IDENTITY(1,1) PRIMARY KEY, Worker INT NOT NULL, Seq INT NOT NULL);
            CREATE TABLE ##GlobalConc (K INT PRIMARY KEY, Hits INT NOT NULL);
            INSERT INTO ##GlobalConc (K, Hits) VALUES (1, 0);
            "#,
        )
        .unwrap();
    }

    let mut handles = Vec::new();
    for worker_id in 0..8_i32 {
        let eng = Arc::clone(&engine);
        handles.push(tokio::task::spawn_blocking(move || {
            let mut sess = eng.open_session("master", "sa").unwrap();
            for seq in 0..15_i32 {
                sess.execute_batch(&format!(
                    r#"
                    BEGIN TRAN;
                    INSERT INTO dbo.ConcItems (Worker, Seq) VALUES ({worker_id}, {seq});
                    COMMIT TRAN;
                    "#
                ))
                .unwrap();

                sess.execute_batch(
                    r#"
                    DECLARE @rc INT;
                    EXEC @rc = sp_getapplock @Resource = N'conc_global', @LockMode = N'Exclusive', @LockOwner = N'Session', @LockTimeout = 5000;
                    UPDATE ##GlobalConc SET Hits = Hits + 1 WHERE K = 1;
                    EXEC sp_releaseapplock @Resource = N'conc_global', @LockOwner = N'Session';
                    "#,
                )
                .unwrap();
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    let mut verifier = engine.open_session("master", "sa").unwrap();
    let out = verifier
        .execute_batch(
            "SELECT COUNT(*) FROM dbo.ConcItems; SELECT Hits FROM ##GlobalConc WHERE K = 1;",
        )
        .unwrap();
    let sets: Vec<_> = out
        .iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(sets[0].rows[0][0], SqlValue::Int(8 * 15));
    assert_eq!(sets[1].rows[0][0], SqlValue::Int(8 * 15));
    drop(verifier);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);

    // Also verify HTTP /healthz endpoint
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let (_tds, health_opt, srv_handle) = start_server_with_options(ServerOptions {
        addr,
        storage: ServerStorage::Memory,
        health_port: Some(0),
        sql_version: SqlServerVersion::default(),
        ..Default::default()
    })
    .await
    .unwrap();
    let health_addr = health_opt.unwrap();
    let mut sock = TcpStream::connect(health_addr).await.unwrap();
    sock.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    sock.read_to_end(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf);
    assert!(resp.contains("200 OK"), "unexpected health resp: {resp}");
    assert!(resp.contains("\"status\":\"ok\""), "missing status ok: {resp}");
    assert!(resp.contains("master"), "missing master db: {resp}");
    srv_handle.abort();
}

fn raw_prelogin_pkt() -> Vec<u8> {
    vec![0x01, 0x00, 0x06, 0x00, 0x01, 0xFF, ENCRYPT_NOT_SUP]
}

fn raw_login7_pkt(db: &str) -> Vec<u8> {
    let mut fixed = vec![0u8; 94];
    fixed[4..8].copy_from_slice(&0x7400_0004_u32.to_le_bytes());
    fixed[8..12].copy_from_slice(&4096_u32.to_le_bytes());
    fixed[25] = 0x02;
    let mut tail = Vec::new();
    let mut append = |slot: usize, text: &str| {
        let off = (94 + tail.len()) as u16;
        let cch = text.encode_utf16().count() as u16;
        for u in text.encode_utf16() {
            tail.extend_from_slice(&u.to_le_bytes());
        }
        fixed[slot..slot + 2].copy_from_slice(&off.to_le_bytes());
        fixed[slot + 2..slot + 4].copy_from_slice(&cch.to_le_bytes());
    };
    append(36, "test-host");
    append(40, "sa");
    append(44, "");
    append(48, "conc-test");
    append(68, db);
    let total = (94 + tail.len()) as u32;
    fixed[0..4].copy_from_slice(&total.to_le_bytes());
    fixed.extend_from_slice(&tail);
    fixed
}

fn raw_all_headers() -> Vec<u8> {
    let mut out = Vec::with_capacity(22);
    out.extend_from_slice(&22_u32.to_le_bytes());
    out.extend_from_slice(&18_u32.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes());
    out.extend_from_slice(&1_u32.to_le_bytes());
    out
}

fn raw_sql_batch(sql: &str) -> Vec<u8> {
    let mut out = raw_all_headers();
    for u in sql.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

fn raw_tm_pkt(req_type: u16) -> Vec<u8> {
    let mut out = raw_all_headers();
    out.extend_from_slice(&req_type.to_le_bytes());
    out.extend_from_slice(&[0, 0]); // isolation + name, or name + flags
    out
}

async fn write_tds_message_with_status(
    sock: &mut TcpStream,
    packet_type: PacketType,
    status: u8,
    payload: &[u8],
) {
    let mut pkt = Vec::with_capacity(8 + payload.len());
    pkt.push(packet_type as u8);
    pkt.push(status | 0x01); // EOM
    pkt.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
    pkt.extend_from_slice(&0_u16.to_be_bytes()); // spid
    pkt.push(1); // packet_id
    pkt.push(0); // window
    pkt.extend_from_slice(payload);
    sock.write_all(&pkt).await.unwrap();
    sock.flush().await.unwrap();
}

async fn connect_raw_tds(addr: SocketAddr, db: &str) -> TcpStream {
    let mut sock = TcpStream::connect(addr).await.unwrap();
    write_tds_message(&mut sock, PacketType::PreLogin, 0, 4096, &raw_prelogin_pkt())
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();
    write_tds_message(&mut sock, PacketType::Login7, 0, 4096, &raw_login7_pkt(db))
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();
    sock
}

#[tokio::test(flavor = "current_thread")]
async fn transaction_manager_commit_does_not_starve_tokio_reactor() {
    let dir = std::env::temp_dir().join(format!("pockettsql_tm_react_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (tds_addr, health_opt, srv_handle) = start_server_with_options(ServerOptions {
        addr: "127.0.0.1:0".parse().unwrap(),
        storage: ServerStorage::Directory(dir.clone()),
        health_port: Some(0),
        ..Default::default()
    })
    .await
    .unwrap();
    let health_addr = health_opt.unwrap();

    // Setup table and Session A holding real SQLite write lock
    let mut cfg = TdsClientConfig::parse(&format!(
        "Server=127.0.0.1,{};User Id=sa;Password=;Encrypt=Disable",
        tds_addr.port()
    ))
    .unwrap();
    cfg.encrypt = TdsEncryptMode::Disable;
    let mut sess_a = TdsClient::connect(cfg.clone()).await.unwrap();
    sess_a.query("CREATE TABLE dbo.T_A (V INT NOT NULL); CREATE TABLE dbo.T_B (V INT NOT NULL);").await.unwrap();
    sess_a
        .query("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; BEGIN TRAN; INSERT INTO dbo.T_A VALUES (1);")
        .await
        .unwrap();

    // Session B opens a TX via TransactionManager, stages a write on T_B (different table -> no LockManager conflict, hits SQLite write lock at COMMIT), and issues TM_COMMIT_XACT (0x07)
    let mut sess_b = connect_raw_tds(tds_addr, "master").await;
    write_tds_message(&mut sess_b, PacketType::TransactionManager, 0, 4096, &raw_tm_pkt(5))
        .await
        .unwrap();
    let _ = read_tds_message(&mut sess_b).await.unwrap().unwrap();

    write_tds_message(&mut sess_b, PacketType::SqlBatch, 0, 4096, &raw_sql_batch("INSERT INTO dbo.T_B VALUES (2);"))
        .await
        .unwrap();
    let _ = read_tds_message(&mut sess_b).await.unwrap().unwrap();

    write_tds_message(&mut sess_b, PacketType::TransactionManager, 0, 4096, &raw_tm_pkt(7))
        .await
        .unwrap();

    // Give Session B time to block on SQLite write lock inside spawn_blocking
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Even on a single-threaded Tokio runtime, Pre-Login + Login7 + query + /healthz MUST respond immediately!
    let t0 = Instant::now();
    let mut sess_c = tokio::time::timeout(Duration::from_secs(2), TdsClient::connect(cfg.clone()))
        .await
        .expect("fresh TDS handshake timed out — reactor starved!")
        .unwrap();
    let rs = tokio::time::timeout(Duration::from_secs(2), sess_c.query("SELECT 1 AS Ok"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rs.rows[0][0], SqlValue::Int(1));

    let mut hsock = TcpStream::connect(health_addr).await.unwrap();
    hsock
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut hbuf = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), hsock.read_to_end(&mut hbuf))
        .await
        .expect("/healthz timed out — reactor starved!")
        .unwrap();
    assert!(String::from_utf8_lossy(&hbuf).contains("200 OK"));
    assert!(t0.elapsed() < Duration::from_secs(2));

    // Release Session A lock; Session B's blocked TM_COMMIT_XACT must finish cleanly
    sess_a.query("COMMIT TRAN;").await.unwrap();
    let (_, _, tm_resp) = tokio::time::timeout(Duration::from_secs(5), read_tds_message(&mut sess_b))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!tm_resp.is_empty());

    let cnt_rs = sess_c.query("SELECT (SELECT COUNT(*) FROM dbo.T_A) + (SELECT COUNT(*) FROM dbo.T_B);").await.unwrap();
    assert_eq!(cnt_rs.rows[0][0], SqlValue::Int(2));

    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transaction_manager_resetconnection_rolls_back_leaked_tx() {
    let dir = std::env::temp_dir().join(format!("pockettsql_tm_reset_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (tds_addr, _h, srv_handle) = start_server_with_options(ServerOptions {
        addr: "127.0.0.1:0".parse().unwrap(),
        storage: ServerStorage::Directory(dir.clone()),
        ..Default::default()
    })
    .await
    .unwrap();

    let mut cfg = TdsClientConfig::parse(&format!(
        "Server=127.0.0.1,{};User Id=sa;Password=;Encrypt=Disable",
        tds_addr.port()
    ))
    .unwrap();
    cfg.encrypt = TdsEncryptMode::Disable;
    let mut other = TdsClient::connect(cfg).await.unwrap();
    other.query("CREATE TABLE dbo.R (V INT NOT NULL);").await.unwrap();

    let mut pooled = connect_raw_tds(tds_addr, "master").await;
    write_tds_message(
        &mut pooled,
        PacketType::SqlBatch,
        0,
        4096,
        &raw_sql_batch("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; BEGIN TRAN; INSERT INTO dbo.R VALUES (999);"),
    )
    .await
    .unwrap();
    let _ = read_tds_message(&mut pooled).await.unwrap().unwrap();

    // Send TM_BEGIN_XACT with status 0x08 (RESETCONNECTION)
    write_tds_message_with_status(&mut pooled, PacketType::TransactionManager, 0x08, &raw_tm_pkt(5)).await;
    let (_, _, tm_resp) = read_tds_message(&mut pooled).await.unwrap().unwrap();
    // Must contain ENVCHANGE (0xE3) for ResetConnection (type 18 = 0x12)
    assert!(
        tm_resp.windows(4).any(|w| w[0] == 0xE3 && w[3] == 18),
        "expected ENVCHANGE ResetConnection in TM response: {:02X?}",
        tm_resp
    );

    // Other connection must immediately be able to write (lock released) and 999 must be rolled back
    other.query("INSERT INTO dbo.R VALUES (100);").await.unwrap();
    let rs = other.query("SELECT COUNT(*) FROM dbo.R WHERE V = 999;").await.unwrap();
    assert_eq!(rs.rows[0][0], SqlValue::Int(0));

    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The client reads nothing until the statement ends, so a server that does
/// not see the attention answers far too late.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_select_takes_an_attention_from_the_client() {
    let (addr, _, server) = start_server_with_options(ServerOptions {
        addr: "127.0.0.1:0".parse().unwrap(),
        storage: ServerStorage::Memory,
        ..Default::default()
    })
    .await
    .unwrap();
    let mut sock = connect_raw_tds(addr, "master").await;
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, v int)",
        "INSERT t SELECT value, 1 FROM GENERATE_SERIES(1, 20000)",
        "CREATE FUNCTION f(@n int) RETURNS int AS BEGIN DECLARE @i int = 0; WHILE @i < 5000 SET @i += 1; RETURN @i END",
        "CREATE FUNCTION g() RETURNS int AS BEGIN DECLARE @i int = 0; WHILE @i < 100000000 SET @i += 1; RETURN @i END",
    ] {
        write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &raw_sql_batch(sql)).await.unwrap();
        read_tds_message(&mut sock).await.unwrap().unwrap();
    }
    for sql in [
        "SELECT SUM(dbo.f(id)) FROM t",
        "SELECT dbo.f(id) FROM t WHERE dbo.f(id) < 0",
        "SELECT dbo.g()",
        "SELECT (SELECT SUM(dbo.f(id)) FROM t)",
    ] {
        write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &raw_sql_batch(sql)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let sent = Instant::now();
        write_tds_message(&mut sock, PacketType::Attention, 0, 4096, &[]).await.unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), read_tds_message(&mut sock)).await;
        let (_, _, body) = answer.unwrap_or_else(|_| panic!("{sql}: no answer")).unwrap().unwrap();
        // DONE with the bit that answers an attention.
        let done = &body[body.len() - 13..];
        assert_eq!((done[0], done[1] & 0x20), (0xFD, 0x20), "{sql}: {:?}", sent.elapsed());
        write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &raw_sql_batch("SELECT COUNT(*) FROM t")).await.unwrap();
        read_tds_message(&mut sock).await.unwrap().unwrap();
    }
    server.abort();
}
