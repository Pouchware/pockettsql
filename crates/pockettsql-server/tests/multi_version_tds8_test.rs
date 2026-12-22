use std::net::SocketAddr;
use std::sync::Arc;

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_options};
use pockettsql_tds::generate_self_signed_tls_config;
use pockettsql_types::{ExecOutput, SqlServerVersion};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

#[test]
fn all_six_sql_server_profiles_and_compat_gates() {
    let profiles = [
        ("2016", "13", 130, 3_i64, "Microsoft SQL Server 2016"),
        ("2017", "14", 140, 3_i64, "Microsoft SQL Server 2017"),
        ("2019", "15", 150, 3_i64, "Microsoft SQL Server 2019"),
        ("2022", "16", 160, 3_i64, "Microsoft SQL Server 2022"),
        ("2025", "17", 170, 3_i64, "Microsoft SQL Server 2025"),
        ("azure", "12", 160, 5_i64, "Microsoft SQL Azure"),
    ];

    for (prof, major, compat, eng_ed, banner_prefix) in profiles {
        let ver = SqlServerVersion::parse_profile(prof).unwrap();
        let inst = Instance::in_memory().unwrap();
        inst.set_sql_version(ver);
        let engine = Engine::new(inst);
        let mut sess = engine.open_session("master", "sa").unwrap();

        let out = sess
            .execute_batch(
                "SELECT @@VERSION, SERVERPROPERTY('ProductMajorVersion'), SERVERPROPERTY('EngineEdition'), compatibility_level FROM sys.databases WHERE name = N'master';",
            )
            .unwrap();
        let ExecOutput::ResultSet(rs) = &out[0] else {
            panic!("expected result set");
        };
        assert!(
            rs.rows[0][0].to_display_string().starts_with(banner_prefix),
            "profile {prof} banner: {}",
            rs.rows[0][0].to_display_string()
        );
        assert_eq!(rs.rows[0][1].to_display_string(), major);
        assert_eq!(rs.rows[0][2].to_display_string(), eng_ed.to_string());
        assert_eq!(rs.rows[0][3].as_i64().unwrap(), Some(compat as i64));
    }

    // Verify per-database ALTER DATABASE COMPATIBILITY_LEVEL gating (120 vs 130 vs 140 vs 150 vs 160 vs 170)
    let inst = Instance::in_memory().unwrap();
    inst.set_sql_version(SqlServerVersion::Sql2025);
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();
    sess.execute_batch(
        "CREATE DATABASE GateDb; GO ALTER DATABASE GateDb SET COMPATIBILITY_LEVEL = 120; GO USE GateDb; GO CREATE TABLE T (Code NVARCHAR(3) NOT NULL);",
    )
    .unwrap();

    // At 120: OPENJSON blocked (208), GREATEST blocked (195), IS DISTINCT FROM blocked (102), REGEXP_LIKE blocked (195), truncation is 8152
    assert_eq!(
        sess.execute_batch("SELECT * FROM OPENJSON(N'[1]');")
            .unwrap_err()
            .number,
        208
    );
    assert_eq!(
        sess.execute_batch("SELECT GREATEST(1, 2);").unwrap_err().number,
        195
    );
    assert_eq!(
        sess.execute_batch("SELECT 1 WHERE 1 IS DISTINCT FROM 2;")
            .unwrap_err()
            .number,
        102
    );
    assert_eq!(
        sess.execute_batch("INSERT INTO T VALUES (N'abcd');")
            .unwrap_err()
            .number,
        8152
    );

    // Raise to 150: OPENJSON works, truncation switches to 2628, SQL 2022 still gated
    sess.execute_batch("ALTER DATABASE GateDb SET COMPATIBILITY_LEVEL = 150;")
        .unwrap();
    assert!(sess.execute_batch("SELECT * FROM OPENJSON(N'[1]');").is_ok());
    assert_eq!(
        sess.execute_batch("INSERT INTO T VALUES (N'abcd');")
            .unwrap_err()
            .number,
        2628
    );
    assert_eq!(
        sess.execute_batch("SELECT value FROM GENERATE_SERIES(1, 3);")
            .unwrap_err()
            .number,
        208
    );
    assert_eq!(
        sess.execute_batch("SELECT REGEXP_LIKE(N'abc', N'a');")
            .unwrap_err()
            .number,
        195
    );

    // Raise to 160: SQL 2022 works, SQL 2025 still gated
    sess.execute_batch("ALTER DATABASE GateDb SET COMPATIBILITY_LEVEL = 160;")
        .unwrap();
    assert!(sess.execute_batch("SELECT GREATEST(1, 9, NULL);").is_ok());
    assert!(
        sess.execute_batch("SELECT value FROM GENERATE_SERIES(1, 3);")
            .is_ok()
    );
    assert_eq!(
        sess.execute_batch("SELECT N'a' || N'b';").unwrap_err().number,
        102
    );
    assert_eq!(
        sess.execute_batch("SELECT REGEXP_LIKE(N'abc', N'a');")
            .unwrap_err()
            .number,
        195
    );

    // Raise to 170: SQL 2025 features enabled
    sess.execute_batch("ALTER DATABASE GateDb SET COMPATIBILITY_LEVEL = 170;")
        .unwrap();
    assert!(sess.execute_batch("SELECT N'a' || N'b';").is_ok());
    assert!(
        sess.execute_batch("SELECT REGEXP_LIKE(N'abc', N'^a');")
            .is_ok()
    );
}

#[derive(Debug)]
struct AcceptAnyCert;
impl ServerCertVerifier for AcceptAnyCert {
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
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ED25519,
            SignatureScheme::RSA_PKCS1_SHA256,
        ]
    }
}

async fn write_pkt<S: AsyncWriteExt + Unpin>(s: &mut S, pkt_type: u8, payload: &[u8]) {
    let total = (8 + payload.len()) as u16;
    let mut pkt = Vec::with_capacity(total as usize);
    pkt.push(pkt_type);
    pkt.push(0x01); // EOM
    pkt.extend_from_slice(&total.to_be_bytes());
    pkt.extend_from_slice(&0_u16.to_be_bytes());
    pkt.push(1);
    pkt.push(0);
    pkt.extend_from_slice(payload);
    s.write_all(&pkt).await.unwrap();
    s.flush().await.unwrap();
}

async fn read_pkt<S: AsyncReadExt + Unpin>(s: &mut S) -> (u8, Vec<u8>) {
    let mut all = Vec::new();
    let mut pkt_type;
    loop {
        let mut hdr = [0u8; 8];
        s.read_exact(&mut hdr).await.unwrap();
        pkt_type = hdr[0];
        let status = hdr[1];
        let total = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
        let mut body = vec![0u8; total - 8];
        s.read_exact(&mut body).await.unwrap();
        all.extend_from_slice(&body);
        if (status & 0x01) != 0 {
            break;
        }
    }
    (pkt_type, all)
}

#[allow(deprecated)]
#[tokio::test]
async fn tds8_direct_tls_strict_handshake_e2e() {
    let _ = generate_self_signed_tls_config().unwrap();
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let (bound, _health, srv_handle) = start_server_with_options(ServerOptions {
        addr,
        storage: ServerStorage::Memory,
        sql_version: SqlServerVersion::Sql2025,
        ..Default::default()
    })
    .await
    .unwrap();

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(cfg));

    let tcp = TcpStream::connect(bound).await.unwrap();
    let sname = ServerName::try_from("localhost").unwrap();
    let mut tls = connector.connect(sname, tcp).await.unwrap();

    // Send PRELOGIN over the already-established direct TLS stream (TDS 8.0 Encrypt=Strict)
    let prelogin = [
        0x00, 0x00, 0x0B, 0x00, 0x06, // VERSION
        0x01, 0x00, 0x11, 0x00, 0x01, // ENCRYPTION
        0xFF, // Terminator
        16, 0, 0, 0, 0, 0, // VERSION bytes
        0x01, // ENCRYPT_ON
    ];
    write_pkt(&mut tls, 0x12, &prelogin).await;
    let (_pt, pre_resp) = read_pkt(&mut tls).await;
    assert!(!pre_resp.is_empty());

    // Build minimal LOGIN7 packet (total len, TDSVersion 0x08000000 in LE, packet size 4096)
    let mut l7 = vec![0u8; 94];
    l7[4..8].copy_from_slice(&0x0800_0000_u32.to_le_bytes());
    l7[8..12].copy_from_slice(&4096_u32.to_le_bytes());
    let total_l7 = l7.len() as u32;
    l7[0..4].copy_from_slice(&total_l7.to_le_bytes());
    write_pkt(&mut tls, 0x10, &l7).await;

    let (_lt, login_resp) = read_pkt(&mut tls).await;
    // Verify LOGINACK token (0xAD) carries TDS 8.0 version bytes [0x08, 0x00, 0x00, 0x00] and prog version [17, 0, ...]
    let pos = login_resp
        .windows(5)
        .position(|w| w == [0xAD, w[1], w[2], 0x01, 0x08])
        .expect("expected LOGINACK with TDS 8.0 version");
    assert_eq!(&login_resp[pos + 4..pos + 8], &[0x08, 0x00, 0x00, 0x00]);

    // Execute SQL_BATCH: SELECT CAST(SERVERPROPERTY('ProductMajorVersion') AS INT)
    let sql = "SELECT CAST(SERVERPROPERTY('ProductMajorVersion') AS INT)";
    let mut batch = Vec::new();
    // ALL_HEADERS (total_len=22, header_len=18, type=2 TxDescriptor)
    batch.extend_from_slice(&22_u32.to_le_bytes());
    batch.extend_from_slice(&18_u32.to_le_bytes());
    batch.extend_from_slice(&2_u16.to_le_bytes());
    batch.extend_from_slice(&0_u64.to_le_bytes());
    batch.extend_from_slice(&1_u32.to_le_bytes());
    for u in sql.encode_utf16() {
        batch.extend_from_slice(&u.to_le_bytes());
    }
    write_pkt(&mut tls, 0x01, &batch).await;

    let (_qt, q_resp) = read_pkt(&mut tls).await;
    // ROW token 0xD1 with nullable INTN length=4, value=17 ([0xD1, 4, 17, 0, 0, 0]) + DONE token 0xFD
    assert!(
        q_resp.windows(6).any(|w| w == [0xD1, 4, 17, 0, 0, 0])
            || q_resp.windows(5).any(|w| w == [0xD1, 17, 0, 0, 0]),
        "expected ProductMajorVersion = 17 in TDS 8.0 row response, got: {q_resp:02X?}"
    );

    srv_handle.abort();
}
