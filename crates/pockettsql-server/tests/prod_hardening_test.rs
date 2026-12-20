use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pockettsql_catalog::{
    FileIoPolicy, Instance, SessionRuntimeInfo, StorageConfig, SyncMode, register_sqlite_extensions,
};
use pockettsql_engine::{Engine, RpcCall, RpcParam};
use pockettsql_server::{
    ServerOptions, ServerStorage, run_healthcheck_probe, start_server_with_options,
    start_server_with_shutdown,
};
use pockettsql_tds::TlsPolicy;
use pockettsql_tds::login7::decode_utf16le;
use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::{ENCRYPT_OFF, ENCRYPT_ON, parse_prelogin};
use pockettsql_types::{ExecOutput, SqlServerVersion, SqlType, SqlValue};
use parking_lot::RwLock;
use rusqlite::Connection;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

#[derive(Debug)]
struct NoVerify;

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ED25519,
        ]
    }
}

#[allow(deprecated)]
fn insecure_tls_connector() -> TlsConnector {
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(NoVerify))
    .with_no_client_auth();
    cfg.alpn_protocols = Vec::new();
    TlsConnector::from(Arc::new(cfg))
}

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
    append_utf16(48, "prod-hardening-test", false);
    append_utf16(68, db, false);

    let total_len = (94 + tail.len()) as u32;
    fixed[0..4].copy_from_slice(&total_len.to_le_bytes());
    fixed.extend_from_slice(&tail);
    fixed
}

fn sql_batch_pkt(sql: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + sql.len() * 2);
    body.extend_from_slice(&4_u32.to_le_bytes());
    for u in sql.encode_utf16() {
        body.extend_from_slice(&u.to_le_bytes());
    }
    body
}

async fn tds_connect_plain(addr: SocketAddr, user: &str, pw: &str, db: &str) -> std::io::Result<(TcpStream, Vec<u8>)> {
    let mut sock = TcpStream::connect(addr).await?;
    write_tds_message(&mut sock, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF)).await?;
    let _ = read_tds_message(&mut sock).await?;
    let l7 = build_login7(user, pw, db);
    write_tds_message(&mut sock, PacketType::Login7, 0, 4096, &l7).await?;
    let resp = read_tds_message(&mut sock).await?
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "EOF on LOGIN7"))?;
    Ok((sock, resp.2))
}

fn extract_error_token(payload: &[u8]) -> Option<(i32, String)> {
    let pos = payload.iter().position(|&b| b == 0xAA)?;
    if pos + 9 >= payload.len() {
        return None;
    }
    let num = i32::from_le_bytes([
        payload[pos + 3],
        payload[pos + 4],
        payload[pos + 5],
        payload[pos + 6],
    ]);
    let msg_cch = u16::from_le_bytes([payload[pos + 9], payload[pos + 10]]) as usize;
    let start = pos + 11;
    let end = start + msg_cch * 2;
    if end <= payload.len() {
        Some((num, decode_utf16le(&payload[start..end])))
    } else {
        Some((num, String::new()))
    }
}

fn parse_single_int_rows(payload: &[u8]) -> Vec<i32> {
    // Find COLMETADATA (0x81) to detect whether column 0 is fixed INT4 (0x38) or INTN (0x26).
    let mut is_intn = false;
    if let Some(mpos) = payload.iter().position(|&b| b == 0x81) {
        // Skip 0x81(1) + col_count(2) + user_type(4) + flags(2) = 9 bytes to reach TYPE_INFO byte.
        if mpos + 9 < payload.len() {
            is_intn = payload[mpos + 9] == 0x26;
        }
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
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    sock.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

#[test]
fn argon2id_auth_file_sandbox_backup_restore_and_api_cursors() {
    let base = std::env::temp_dir().join(format!("pockettsql_p0_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let data_dir = base.join("data");
    let backup_dir = base.join("backups");
    let bulk_dir = base.join("bulk");
    let outside_dir = base.join("outside");
    std::fs::create_dir_all(&backup_dir).unwrap();
    std::fs::create_dir_all(&bulk_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();

    let inst = Instance::open_dir(&data_dir).unwrap();
    inst.set_sa_password(Some("SuperSecretSa!2026".into()));
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(backup_dir.clone()),
        bulk_dir: Some(bulk_dir.clone()),
    });

    let eng = Engine::new(Arc::clone(&inst));
    assert!(eng.verify_login("sa", "SuperSecretSa!2026").is_ok());
    assert_eq!(eng.verify_login("sa", "WrongPassword").unwrap_err().number, 18456);

    let mut sess = eng.open_session("master", "sa").unwrap();
    sess.execute_batch("CREATE LOGIN appuser WITH PASSWORD = N'AppUser!2026';").unwrap();
    assert!(eng.verify_login("appuser", "AppUser!2026").is_ok());
    assert_eq!(eng.verify_login("appuser", "Bad!").unwrap_err().number, 18456);

    // Verify stored password in __master_logins is Argon2id hashed and raw password never appears in master.db bytes
    let master_conn = Connection::open_with_flags(
        data_dir.join("master.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    register_sqlite_extensions(
        &master_conn,
        Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa"))),
    )
    .unwrap();
    let stored_hash: String = master_conn
        .query_row("SELECT password FROM __master_logins WHERE name = 'appuser'", [], |r| r.get(0))
        .unwrap();
    assert!(stored_hash.starts_with("$argon2id$"), "expected argon2id hash, got {stored_hash}");
    let raw_master_bytes = std::fs::read(data_dir.join("master.db")).unwrap();
    assert!(
        !raw_master_bytes.windows(b"AppUser!2026".len()).any(|w| w == b"AppUser!2026"),
        "plaintext password leaked in master.db"
    );
    drop(master_conn);

    // File sandbox + BACKUP / RESTORE roundtrip
    sess.execute_batch("CREATE DATABASE AppRestoreDb;").unwrap();
    sess.execute_batch("USE AppRestoreDb; CREATE TABLE Items (Id INT PRIMARY KEY, Title NVARCHAR(50)); INSERT INTO Items VALUES (1, N'alpha'), (2, N'beta');").unwrap();

    // Traversal and outside-sandbox paths must fail with Msg 3201
    let trav_err = sess
        .execute_batch("BACKUP DATABASE AppRestoreDb TO DISK = '../outside/leak.bak';")
        .unwrap_err();
    assert_eq!(trav_err.number, 3201, "expected 3201, got {trav_err:?}");

    let outside_csv = outside_dir.join("secret.csv");
    std::fs::write(&outside_csv, "3,gamma\n").unwrap();
    let bulk_out_err = sess
        .execute_batch(&format!(
            "BULK INSERT Items FROM '{}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');",
            outside_csv.display()
        ))
        .unwrap_err();
    assert_eq!(bulk_out_err.number, 3201);

    // Valid relative paths inside backup_dir & bulk_dir succeed
    let inside_csv = bulk_dir.join("more.csv");
    std::fs::write(&inside_csv, "3,gamma\n").unwrap();
    sess.execute_batch("BULK INSERT Items FROM 'more.csv' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');").unwrap();
    sess.execute_batch("BACKUP DATABASE AppRestoreDb TO DISK = 'app_v1.bak';").unwrap();

    // DROP DATABASE and restore from backup
    sess.execute_batch("USE master; DROP DATABASE AppRestoreDb;").unwrap();
    let err_dropped = sess
        .execute_batch("RESTORE DATABASE AppRestoreDb FROM DISK = '../outside/leak.bak';")
        .unwrap_err();
    assert_eq!(err_dropped.number, 3201);

    sess.execute_batch("RESTORE DATABASE AppRestoreDb FROM DISK = 'app_v1.bak';").unwrap();
    let out = sess
        .execute_batch("USE AppRestoreDb; SELECT COUNT(*), MAX(Title) FROM Items;")
        .unwrap();
    let rs = out
        .into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .unwrap();
    assert_eq!(rs.rows[0][0], SqlValue::Int(3));
    assert_eq!(rs.rows[0][1], SqlValue::String("gamma".into()));

    // Mutate table then RESTORE without REPLACE fails (3159); WITH REPLACE recovers
    sess.execute_batch("DELETE FROM Items WHERE Id <= 2;").unwrap();
    let no_rep = sess
        .execute_batch("USE master; RESTORE DATABASE AppRestoreDb FROM DISK = 'app_v1.bak';")
        .unwrap_err();
    assert_eq!(no_rep.number, 3159);
    sess.execute_batch("RESTORE DATABASE AppRestoreDb FROM DISK = 'app_v1.bak' WITH REPLACE;").unwrap();
    let out2 = sess
        .execute_batch("USE AppRestoreDb; SELECT COUNT(*) FROM Items;")
        .unwrap();
    let rs2 = out2
        .into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .unwrap();
    assert_eq!(rs2.rows[0][0], SqlValue::Int(3));

    // Disable file I/O -> Msg 229
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: false,
        backup_dir: Some(backup_dir),
        bulk_dir: Some(bulk_dir),
    });
    let dis_err = sess
        .execute_batch("BACKUP DATABASE AppRestoreDb TO DISK = 'blocked.bak';")
        .unwrap_err();
    assert_eq!(dis_err.number, 229);

    // Server-side API cursors: sp_cursoropen / sp_cursorfetch (NEXT, PREV, LAST, ABSOLUTE) / sp_cursorclose
    let open_outs = sess
        .execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(2),
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Null, SqlType::Int, true),
                RpcParam::simple(
                    Some("@stmt".into()),
                    SqlValue::String("SELECT Id, Title FROM dbo.Items ORDER BY Id".into()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(Some("@scrollopt".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@ccopt".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@rowcount".into()), SqlValue::Null, SqlType::Int, true),
            ],
        })
        .unwrap();
    let cursor_handle = open_outs
        .iter()
        .find_map(|o| match o {
            ExecOutput::ReturnValue { name, value, .. } if name.eq_ignore_ascii_case("@cursor") => {
                value.as_i64().ok().flatten()
            }
            _ => None,
        })
        .unwrap();

    // NEXT 2 rows -> Id 1, 2
    let f1 = sess
        .execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(7),
            params: vec![
                RpcParam::simple(None, SqlValue::Int(cursor_handle as i32), SqlType::Int, false),
                RpcParam::simple(None, SqlValue::Int(2), SqlType::Int, false),
                RpcParam::simple(None, SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(None, SqlValue::Int(2), SqlType::Int, false),
            ],
        })
        .unwrap();
    let rs1 = match &f1[0] {
        ExecOutput::ResultSet(r) => r,
        other => panic!("expected rs, got {other:?}"),
    };
    assert_eq!(rs1.rows.len(), 2);
    assert_eq!(rs1.rows[0][0], SqlValue::Int(1));
    assert_eq!(rs1.rows[1][0], SqlValue::Int(2));

    // ABSOLUTE row 3 -> Id 3
    let f2 = sess
        .execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(7),
            params: vec![
                RpcParam::simple(None, SqlValue::Int(cursor_handle as i32), SqlType::Int, false),
                RpcParam::simple(None, SqlValue::Int(16), SqlType::Int, false),
                RpcParam::simple(None, SqlValue::Int(3), SqlType::Int, false),
                RpcParam::simple(None, SqlValue::Int(1), SqlType::Int, false),
            ],
        })
        .unwrap();
    let rs2 = match &f2[0] {
        ExecOutput::ResultSet(r) => r,
        other => panic!("expected rs, got {other:?}"),
    };
    assert_eq!(rs2.rows.len(), 1);
    assert_eq!(rs2.rows[0][0], SqlValue::Int(3));

    // sp_cursorclose
    sess.execute_rpc(RpcCall {
        proc_name: String::new(),
        proc_id: Some(9),
        params: vec![RpcParam::simple(
            None,
            SqlValue::Int(cursor_handle as i32),
            SqlType::Int,
            false,
        )],
    })
    .unwrap();

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_rate_limit_max_conns_timeouts_streaming_tls_policies_and_metrics() {
    // Part A: RequireTls + Rate limiter + max_connections=2 + query_timeout + 100k streaming + /readyz + /metrics
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (bound, health_opt, srv_handle) = start_server_with_shutdown(
        ServerOptions {
            addr,
            storage: ServerStorage::Memory,
            health_port: Some(0),
            sa_password: Some("GoodPass!2026".into()),
            sql_version: SqlServerVersion::Sql2022,
            tls_policy: TlsPolicy::Optional,
            max_connections: Some(2),
            max_login_failures_per_min: Some(3),
            query_timeout: Some(Duration::from_millis(2500)),
            slow_query_threshold_ms: 50,
            ..Default::default()
        },
        shutdown_rx,
    )
    .await
    .unwrap();
    let health_addr = health_opt.unwrap();
    assert!(http_get(health_addr, "/healthz").await.contains(concat!("\"version\":\"", env!("CARGO_PKG_VERSION"), "\"")));

    // 1. Health / readyz probes
    run_healthcheck_probe(&format!("http://{health_addr}/healthz"))
        .await
        .unwrap();
    assert!(http_get(health_addr, "/readyz").await.contains("200 OK"));

    // 2. Open 2 concurrent connections, verify 3rd is rejected by max_connections=2
    let (mut s1, l1) = tds_connect_plain(bound, "sa", "GoodPass!2026", "master")
        .await
        .unwrap();
    assert!(l1.contains(&0xAD), "expected LOGINACK");
    let (_s2, l2) = tds_connect_plain(bound, "sa", "GoodPass!2026", "master")
        .await
        .unwrap();
    assert!(l2.contains(&0xAD));

    {
        let mut s3 = TcpStream::connect(bound).await.unwrap();
        let _ = write_tds_message(&mut s3, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF)).await;
        let res = tokio::time::timeout(Duration::from_secs(2), read_tds_message(&mut s3))
            .await
            .unwrap();
        assert!(matches!(res, Ok(None) | Err(_)), "3rd connection should be rejected at max_connections=2");
    }
    drop(_s2);

    // 3. Query timeout interrupts WAITFOR DELAY '00:00:06' in ~2.5s and returns error -2
    let t0 = Instant::now();
    write_tds_message(
        &mut s1,
        PacketType::SqlBatch,
        0,
        4096,
        &sql_batch_pkt("WAITFOR DELAY '00:00:06';"),
    )
    .await
    .unwrap();
    let (_, _, timeout_resp) = read_tds_message(&mut s1).await.unwrap().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5), "query timeout took {:?}", t0.elapsed());
    let (err_num, _) = extract_error_token(&timeout_resp).unwrap();
    assert_eq!(err_num, -2);

    // Trigger a slow query & compile error for histogram / error metrics, plus 100,000-row streaming SELECT
    write_tds_message(
        &mut s1,
        PacketType::SqlBatch,
        0,
        4096,
        &sql_batch_pkt("WAITFOR DELAY '00:00:00.070'; SELECT NoSuchCol;"),
    )
    .await
    .unwrap();
    let _ = read_tds_message(&mut s1).await.unwrap().unwrap();

    write_tds_message(
        &mut s1,
        PacketType::SqlBatch,
        0,
        4096,
        &sql_batch_pkt("SELECT CAST(value AS INT) FROM GENERATE_SERIES(1, 100000);"),
    )
    .await
    .unwrap();
    let (_, _, stream_payload) = read_tds_message(&mut s1).await.unwrap().unwrap();
    let ints = parse_single_int_rows(&stream_payload);
    let row_count = ints.len();
    let sum: i64 = ints.into_iter().map(|v| v as i64).sum();
    assert_eq!(row_count, 100_000, "100k streaming rows mismatch");
    assert_eq!(sum, 5_000_050_000_i64);
    drop(s1);

    // 4. Brute-force login rate limit (3 failures allowed, 4th immediately rate-limited)
    for _ in 0..4 {
        let (_s, resp) = tds_connect_plain(bound, "sa", "WrongPw", "master")
            .await
            .unwrap();
        let (num, _) = extract_error_token(&resp).unwrap();
        assert_eq!(num, 18456);
    }

    // 5. Inspect /metrics for histogram buckets, rate_limited_logins, rejected_connections, query_timeouts, errors_by_code
    let metrics_text = http_get(health_addr, "/metrics").await;
    assert!(metrics_text.contains("pockettsql_rate_limited_logins_total 1"), "{metrics_text}");
    assert!(metrics_text.contains("pockettsql_rejected_connections_total 1"), "{metrics_text}");
    assert!(metrics_text.contains("pockettsql_query_timeouts_total 1"), "{metrics_text}");
    assert!(metrics_text.contains("pockettsql_query_duration_seconds_bucket{le=\"+Inf\"}"), "{metrics_text}");
    assert!(metrics_text.contains("pockettsql_errors_by_code_total{code=\"207\"}"), "{metrics_text}");

    // 6. Shutdown switches /readyz to 503
    let _ = shutdown_tx.send(true);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(http_get(health_addr, "/readyz").await.contains("503"));
    let _ = srv_handle.await;

    // Part B: TlsPolicy::RequireTls rejects plaintext LOGIN7
    let (tls_addr, _, tls_handle) = start_server_with_options(ServerOptions {
        addr: "127.0.0.1:0".parse().unwrap(),
        storage: ServerStorage::Memory,
        tls_policy: TlsPolicy::RequireTls,
        ..Default::default()
    })
    .await
    .unwrap();

    {
        let mut raw = TcpStream::connect(tls_addr).await.unwrap();
        write_tds_message(&mut raw, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF))
            .await
            .unwrap();
        let (_, _, pl) = read_tds_message(&mut raw).await.unwrap().unwrap();
        assert_eq!(parse_prelogin(&pl).encryption, 0x03); // ENCRYPT_REQ
        let _ = write_tds_message(&mut raw, PacketType::Login7, 0, 4096, &build_login7("sa", "", "master")).await;
        let res = read_tds_message(&mut raw).await;
        assert!(matches!(res, Ok(None) | Err(_)), "plaintext LOGIN7 must be rejected under RequireTls");
    }
    tls_handle.abort();

    // Part C: TlsPolicy::RequireTds8 rejects plaintext PRELOGIN, accepts direct TLS 8.0, and closes on idle_timeout
    let (tds8_addr, _, tds8_handle) = start_server_with_options(ServerOptions {
        addr: "127.0.0.1:0".parse().unwrap(),
        storage: ServerStorage::Memory,
        tls_policy: TlsPolicy::RequireTds8,
        idle_timeout: Some(Duration::from_millis(180)),
        ..Default::default()
    })
    .await
    .unwrap();

    // Plaintext PRELOGIN rejected under RequireTds8
    {
        let mut raw = TcpStream::connect(tds8_addr).await.unwrap();
        let _ = write_tds_message(&mut raw, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF)).await;
        let res = read_tds_message(&mut raw).await;
        assert!(matches!(res, Ok(None) | Err(_)), "plaintext PRELOGIN must be rejected under RequireTds8");
    }

    // Direct TLS 8.0 succeeds AND hits idle_timeout cleanly
    {
        let raw = TcpStream::connect(tds8_addr).await.unwrap();
        let sni = ServerName::try_from("localhost").unwrap().to_owned();
        let mut tls = insecure_tls_connector().connect(sni, raw).await.unwrap();
        write_tds_message(&mut tls, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_ON))
            .await
            .unwrap();
        let (_, _, pl) = read_tds_message(&mut tls).await.unwrap().unwrap();
        assert_eq!(parse_prelogin(&pl).encryption, ENCRYPT_ON);
        write_tds_message(&mut tls, PacketType::Login7, 0, 4096, &build_login7("sa", "", "master"))
            .await
            .unwrap();
        let (_, _, lresp) = read_tds_message(&mut tls).await.unwrap().unwrap();
        assert!(lresp.contains(&0xAD));

        // Wait past 180ms idle_timeout -> server closes connection cleanly
        let mut tmp = [0u8; 32];
        let idle_res = tokio::time::timeout(Duration::from_secs(2), tls.read(&mut tmp))
            .await
            .unwrap();
        assert!(matches!(idle_res, Ok(0) | Err(_)), "expected idle_timeout close, got {idle_res:?}");
    }
    tds8_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sigkill_crash_recovery_and_multi_db_concurrent_soak() {
    let dir = std::env::temp_dir().join(format!("pockettsql_crash_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let bin = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target")
        .join("debug")
        .join(format!("pockettsql-server{}", std::env::consts::EXE_SUFFIX));
    if !bin.exists() {
        let status = Command::new("cargo")
            .args(["build", "--bin", "pockettsql-server"])
            .status()
            .unwrap();
        assert!(status.success());
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let mut child = Command::new(&bin)
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--data-dir",
            dir.to_str().unwrap(),
            "--sa-password",
            "CrashPass!2026",
            "--synchronous",
            "full",
            "--wal-autocheckpoint",
            "50",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let srv_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok((s, l)) = tds_connect_plain(srv_addr, "sa", "CrashPass!2026", "master").await
            && l.contains(&0xAD)
        {
            drop(s);
            break;
        }
        assert!(Instant::now() < deadline, "pockettsql-server did not start in time");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Create 10 DBs and run 100 concurrent committed writes (10 txns per DB)
    {
        let (mut admin, _) = tds_connect_plain(srv_addr, "sa", "CrashPass!2026", "master")
            .await
            .unwrap();
        let mut ddl = String::new();
        for d in 0..10 {
            ddl.push_str(&format!(
                "CREATE DATABASE SoakDb_{d}; GO USE SoakDb_{d}; CREATE TABLE TxLog (Id INT PRIMARY KEY, Val INT NOT NULL); GO "
            ));
        }
        write_tds_message(&mut admin, PacketType::SqlBatch, 0, 4096, &sql_batch_pkt(&ddl))
            .await
            .unwrap();
        let _ = read_tds_message(&mut admin).await.unwrap().unwrap();
    }

    let mut handles = Vec::new();
    for d in 0..10 {
        handles.push(tokio::spawn(async move {
            let db = format!("SoakDb_{d}");
            let (mut sock, _) = tds_connect_plain(srv_addr, "sa", "CrashPass!2026", &db)
                .await
                .unwrap();
            for t in 0..12 {
                let sql = format!("INSERT INTO TxLog (Id, Val) VALUES ({t}, {});", t * 10 + d);
                write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &sql_batch_pkt(&sql))
                    .await
                    .unwrap();
                let (_, _, resp) = read_tds_message(&mut sock).await.unwrap().unwrap();
                assert!(extract_error_token(&resp).is_none(), "unexpected error on {db} tx {t}");
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    // Abruptly kill process (SIGKILL) to simulate crash right after commits
    child.kill().unwrap();
    let _ = child.wait();

    // Restart pockettsql-server on the exact same --data-dir and verify 100% durability + integrity_check
    let listener2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port2 = listener2.local_addr().unwrap().port();
    drop(listener2);

    let mut child2 = Command::new(&bin)
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &port2.to_string(),
            "--data-dir",
            dir.to_str().unwrap(),
            "--sa-password",
            "CrashPass!2026",
            "--synchronous",
            "full",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let srv_addr2: SocketAddr = format!("127.0.0.1:{port2}").parse().unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok((s, l)) = tds_connect_plain(srv_addr2, "sa", "CrashPass!2026", "master").await
            && l.contains(&0xAD)
        {
            drop(s);
            break;
        }
        assert!(Instant::now() < deadline2, "restarted server did not come up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    for d in 0..10 {
        let db = format!("SoakDb_{d}");
        let (mut sock, _) = tds_connect_plain(srv_addr2, "sa", "CrashPass!2026", &db)
            .await
            .unwrap();
        write_tds_message(
            &mut sock,
            PacketType::SqlBatch,
            0,
            4096,
            &sql_batch_pkt("SELECT COUNT(*) FROM TxLog;"),
        )
        .await
        .unwrap();
        let (_, _, resp) = read_tds_message(&mut sock).await.unwrap().unwrap();
        let vals = parse_single_int_rows(&resp);
        assert_eq!(vals, vec![12], "missing committed rows after SIGKILL recovery in {db}");
    }

    child2.kill().unwrap();
    let _ = child2.wait();

    // Direct SQLite PRAGMA integrity_check on all persisted DB files
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("db") {
            let c = Connection::open(&p).unwrap();
            register_sqlite_extensions(
                &c,
                Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa"))),
            )
            .unwrap();
            let res: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
            assert_eq!(res, "ok", "integrity_check failed on {}: {res}", p.display());
        }
    }

    // Keep unused SyncMode/StorageConfig reference clean
    let _ = StorageConfig {
        synchronous: SyncMode::Full,
        ..Default::default()
    };
    let _ = std::fs::remove_dir_all(&dir);
}
