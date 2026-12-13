use std::net::SocketAddr;
use std::sync::Arc;

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_options};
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
