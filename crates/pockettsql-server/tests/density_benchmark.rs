use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_options};
use pockettsql_types::SqlServerVersion;
use pockettsql_types::{ExecOutput, SqlValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn density_50_preview_dbs_backup_and_metrics() {
    let dir = std::env::temp_dir().join(format!("pockettsql_density_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let start = Instant::now();
    let inst = Instance::open_dir(&dir).unwrap();
    let engine = Engine::new(Arc::clone(&inst));

    let mut handles = Vec::new();
    for db_idx in 0..50_usize {
        let eng = Arc::clone(&engine);
        let backup_file = dir.join(format!("snap_{db_idx}.sqlite"));
        handles.push(tokio::task::spawn_blocking(move || {
            let db_name = format!("PreviewApp_{db_idx:02}");
            let mut s = eng.open_session("master", "sa").unwrap();
            s.execute_batch(&format!("CREATE DATABASE {db_name}; GO USE {db_name};"))
                .unwrap();
            s.execute_batch(
                r#"
                CREATE TABLE dbo.Users (
                    Id INT IDENTITY(1,1) PRIMARY KEY,
                    Email NVARCHAR(100) NOT NULL,
                    Score INT NOT NULL,
                    Doubled AS (Score * 2) PERSISTED,
                    CONSTRAINT CK_Score CHECK (Score >= 0)
                );
                INSERT INTO dbo.Users (Email, Score) VALUES (N'a@example.com', 10), (N'b@example.com', 25);
                "#,
            )
            .unwrap();

            let out = s
                .execute_batch(
                    r#"
                    SELECT SUM(Doubled) FROM dbo.Users;
                    SELECT COUNT(*) FROM sys.columns c JOIN sys.objects o ON o.object_id = c.object_id WHERE o.type IN ('U', 'V') AND o.name = N'Users';
                    "#,
                )
                .unwrap();
            let sets: Vec<_> = out
                .iter()
                .filter_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r),
                    _ => None,
                })
                .collect();
            assert_eq!(sets[0].rows[0][0], SqlValue::Int(70));
            assert_eq!(sets[1].rows[0][0], SqlValue::Int(4));

            if db_idx == 0 {
                let b_path = backup_file.to_string_lossy().replace('\'', "''");
                s.execute_batch(&format!("BACKUP DATABASE {db_name} TO DISK = N'{b_path}';"))
                    .unwrap();
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    let elapsed = start.elapsed();
    let snap = dir.join("snap_0.sqlite");
    assert!(snap.exists(), "backup snapshot missing");
    assert!(std::fs::metadata(&snap).unwrap().len() > 0);
    assert!(inst.total_disk_bytes() > 0);
    assert!(elapsed.as_secs() < 30, "50-DB density benchmark took too long: {elapsed:?}");

    drop(engine);
    drop(inst);

    // Verify /metrics and /healthz endpoints on an HTTP-enabled server
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let (_tds, health_opt, srv_handle) = start_server_with_options(ServerOptions {
        addr,
        storage: ServerStorage::Directory(dir.clone()),
        health_port: Some(0),
        sql_version: SqlServerVersion::default(),
        ..Default::default()
    })
    .await
    .unwrap();
    let health_addr = health_opt.unwrap();

    let mut sock = TcpStream::connect(health_addr).await.unwrap();
    sock.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut mbuf = Vec::new();
    sock.read_to_end(&mut mbuf).await.unwrap();
    let mresp = String::from_utf8_lossy(&mbuf);
    assert!(mresp.contains("pockettsql_active_connections"), "missing metric: {mresp}");
    assert!(mresp.contains("pockettsql_total_queries"), "missing metric: {mresp}");
    assert!(mresp.contains("pockettsql_databases"), "missing metric: {mresp}");

    let mut hsock = TcpStream::connect(health_addr).await.unwrap();
    hsock
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut hbuf = Vec::new();
    hsock.read_to_end(&mut hbuf).await.unwrap();
    let hresp = String::from_utf8_lossy(&hbuf);
    assert!(hresp.contains("\"status\":\"ok\"") && hresp.contains("\"version\":\"0.25.0\""), "unexpected healthz: {hresp}");

    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
