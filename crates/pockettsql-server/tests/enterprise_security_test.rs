use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use pockettsql_catalog::FileIoPolicy;
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_shutdown};
use pockettsql_tds::FedAuthConfig;
use pockettsql_tds::login7::{decode_utf16le, encode_utf16le};
use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::ENCRYPT_OFF;
use serde::Serialize;
use tokio::net::TcpStream;

fn prelogin_pkt(enc: u8) -> Vec<u8> {
    vec![0x01, 0x00, 0x06, 0x00, 0x01, 0xFF, enc]
}

fn build_login7_with_featureext(
    user: &str,
    password: &str,
    db: &str,
    column_encryption: bool,
    fedauth_token: Option<&str>,
) -> Vec<u8> {
    let mut fixed = vec![0u8; 94];
    fixed[8..12].copy_from_slice(&4096_u32.to_le_bytes());
    if column_encryption || fedauth_token.is_some() {
        fixed[27] |= 0x10; // fExtension
    }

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
    append_utf16(48, "enterprise_security_test", false);
    append_utf16(68, db, false);

    if column_encryption || fedauth_token.is_some() {
        let dw_off_slot = (94 + tail.len()) as u16;
        fixed[86..88].copy_from_slice(&dw_off_slot.to_le_bytes());
        fixed[88..90].copy_from_slice(&4_u16.to_le_bytes());
        let ext_start = (94 + tail.len() + 4) as u32;
        tail.extend_from_slice(&ext_start.to_le_bytes());

        if let Some(tok) = fedauth_token {
            let tok_bytes = encode_utf16le(tok);
            let data_len = (1 + 4 + tok_bytes.len()) as u32;
            tail.push(0x02); // FEDAUTH
            tail.extend_from_slice(&data_len.to_le_bytes());
            tail.push(0x02); // SecurityToken option
            tail.extend_from_slice(&(tok_bytes.len() as u32).to_le_bytes());
            tail.extend_from_slice(&tok_bytes);
        }
        if column_encryption {
            tail.push(0x04); // COLUMNENCRYPTION
            tail.extend_from_slice(&1_u32.to_le_bytes());
            tail.push(0x01); // version 1
        }
        tail.push(0xFF); // FeatureId terminator
    }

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

async fn tds_handshake(
    addr: SocketAddr,
    user: &str,
    pw: &str,
    db: &str,
    col_enc: bool,
    fedauth: Option<&str>,
) -> (TcpStream, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    write_tds_message(&mut s, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF))
        .await
        .unwrap();
    let _ = read_tds_message(&mut s).await.unwrap().unwrap();
    let l7 = build_login7_with_featureext(user, pw, db, col_enc, fedauth);
    write_tds_message(&mut s, PacketType::Login7, 0, 4096, &l7)
        .await
        .unwrap();
    let (_, _, resp) = read_tds_message(&mut s).await.unwrap().unwrap();
    (s, resp)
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

fn contains_utf16(payload: &[u8], needle: &str) -> bool {
    let enc = encode_utf16le(needle);
    payload.windows(enc.len()).any(|w| w == enc.as_slice())
}

fn parse_single_int_rows(payload: &[u8], column_encryption: bool) -> Vec<i32> {
    let mut vals = Vec::new();
    let mut i = 0;
    while i < payload.len() {
        match payload[i] {
            0xfd..=0xff => i += 13, // DONE, DONEPROC, DONEINPROC
            0x81 => {
                assert_eq!(&payload[i+1..i+3], &[1, 0]);
                i += 3; // token, count
                if column_encryption {
                    assert_eq!(&payload[i..i+2], &[0, 0]);
                    i += 2; // empty CEK table when negotiated
                }
                i += 6; // user type, flags
                let intn = payload[i] == 0x26;
                if intn {
                    assert_eq!(payload[i+1], 4);
                    i += 2;
                } else {
                    assert_eq!(payload[i], 0x38);
                    i += 1;
                }
                i += 1 + 2 * usize::from(payload[i]);
                while payload.get(i) == Some(&0xd1) {
                    i += 1;
                    if intn {
                        assert_eq!(payload[i], 4);
                        i += 1;
                    }
                    vals.push(i32::from_le_bytes(payload[i..i+4].try_into().unwrap()));
                    i += 4;
                }
            }
            0xab | 0xe3 => i += 3 + usize::from(u16::from_le_bytes([payload[i+1], payload[i+2]])),
            token => panic!("unexpected TDS token {token:#x} at {i}"),
        }
    }
    vals
}

#[derive(Serialize)]
struct TestClaims<'a> {
    sub: &'a str,
    upn: &'a str,
    iss: &'a str,
    aud: &'a str,
    exp: usize,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tde_aes256_gcm_backup_and_restore_e2e() {
    let base = std::env::temp_dir().join(format!("pockettsql_tde_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let enc_bak = base.join("app_encrypted.bak");
    let policy = FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(base.clone()),
        bulk_dir: None,
    };

    // Server A with TDE master key creates encrypted DB and backup.
    let (stx_a, srx_a) = tokio::sync::watch::channel(false);
    let (addr_a, _, handle_a) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(base.join("srv_a")),
            sa_password: Some("SecPass!2026".into()),
            file_io_policy: policy.clone(),
            tde_master_key: Some("EnterpriseRootKey!2026".into()),
            wal_checkpoint_interval: None,
            ..Default::default()
        },
        srx_a,
    )
    .await
    .unwrap();

    let (mut sa, lresp) = tds_handshake(addr_a, "sa", "SecPass!2026", "master", false, None).await;
    assert!(lresp.contains(&0xAD));
    let ddl = format!(
        "CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'DmkPass!2026';
         CREATE CERTIFICATE TdeCert WITH SUBJECT = 'AppSec TDE Certificate';
         CREATE DATABASE AppSec;
         GO
         USE AppSec;
         CREATE TABLE dbo.Vault (Id INT PRIMARY KEY, SecretCode INT NOT NULL);
         INSERT INTO dbo.Vault VALUES (1, 7777);
         CREATE DATABASE ENCRYPTION KEY WITH ALGORITHM = AES_256 ENCRYPTION BY SERVER CERTIFICATE TdeCert;
         ALTER DATABASE AppSec SET ENCRYPTION ON;
         BACKUP DATABASE AppSec TO DISK = '{}';",
        enc_bak.display()
    );
    let ddl_resp = exec_sql(&mut sa, &ddl).await;
    assert!(extract_errors(&ddl_resp).is_empty(), "TDE DDL err: {:?}", extract_errors(&ddl_resp));

    let dm_resp = exec_sql(
        &mut sa,
        "SELECT encryption_state FROM sys.dm_database_encryption_keys WHERE database_id = DB_ID(N'AppSec');",
    )
    .await;
    assert_eq!(parse_single_int_rows(&dm_resp, false), vec![3]);
    let dek_bytes = std::fs::read(&enc_bak).unwrap();
    assert!(dek_bytes.starts_with(b"MSQLTDE1"), "expected AES-256-GCM MSQLTDE1 header");
    drop(sa);
    let _ = stx_a.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle_a).await;

    // Server B with wrong TDE master key fails restore with Msg 33111.
    let (stx_b, srx_b) = tokio::sync::watch::channel(false);
    let (addr_b, _, handle_b) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(base.join("srv_b")),
            sa_password: Some("SecPass!2026".into()),
            file_io_policy: policy.clone(),
            tde_master_key: Some("WrongMasterKey".into()),
            wal_checkpoint_interval: None,
            ..Default::default()
        },
        srx_b,
    )
    .await
    .unwrap();
    let (mut sb, _) = tds_handshake(addr_b, "sa", "SecPass!2026", "master", false, None).await;
    let bad_restore = exec_sql(
        &mut sb,
        &format!("RESTORE DATABASE AppSec FROM DISK = '{}';", enc_bak.display()),
    )
    .await;
    let bad_errs = extract_errors(&bad_restore);
    assert!(
        bad_errs.iter().any(|(n, _)| *n == 33111),
        "expected Msg 33111 on wrong master key, got {bad_errs:?}"
    );
    drop(sb);
    let _ = stx_b.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle_b).await;

    // Server C with matching TDE master key restores decrypted database intact.
    let (stx_c, srx_c) = tokio::sync::watch::channel(false);
    let (addr_c, _, handle_c) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(base.join("srv_c")),
            sa_password: Some("SecPass!2026".into()),
            file_io_policy: policy,
            tde_master_key: Some("EnterpriseRootKey!2026".into()),
            wal_checkpoint_interval: None,
            ..Default::default()
        },
        srx_c,
    )
    .await
    .unwrap();
    let (mut sc, _) = tds_handshake(addr_c, "sa", "SecPass!2026", "master", false, None).await;
    let ok_restore = exec_sql(
        &mut sc,
        &format!(
            "RESTORE DATABASE AppSec FROM DISK = '{}'; USE AppSec; SELECT SecretCode FROM dbo.Vault;",
            enc_bak.display()
        ),
    )
    .await;
    assert!(extract_errors(&ok_restore).is_empty(), "{:?}", extract_errors(&ok_restore));
    assert_eq!(parse_single_int_rows(&ok_restore, false), vec![7777]);

    drop(sc);
    let _ = stx_c.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle_c).await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn always_encrypted_and_entra_fedauth_jwt_e2e() {
    let secret = "super-secret-entra-signing-key-32bytes";
    let issuer = "https://login.microsoftonline.com/contoso-tenant/v2.0";
    let audience = "https://database.windows.net/";

    let (stx, srx) = tokio::sync::watch::channel(false);
    let (addr, _, handle) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Memory,
            sa_password: Some("SecPass!2026".into()),
            wal_checkpoint_interval: None,
            fedauth: Some(FedAuthConfig {
                issuer: Some(issuer.into()),
                audience: Some(audience.into()),
                hs256_secret: Some(secret.into()),
                rsa_pub_pem: None,
                ..Default::default()
            }),
            ..Default::default()
        },
        srx,
    )
    .await
    .unwrap();

    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as usize;
    let valid_jwt = encode(
        &Header::new(Algorithm::HS256),
        &TestClaims {
            sub: "sub-123",
            upn: "alice@contoso.com",
            iss: issuer,
            aud: audience,
            exp: now + 300,
        },
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap();

    // 1. Valid FEDAUTH JWT + COLUMNENCRYPTION FEATUREEXT (0x02 + 0x04)
    let (mut s_jwt, login_resp) =
        tds_handshake(addr, "", "", "master", true, Some(&valid_jwt)).await;
    assert!(login_resp.contains(&0xAD), "expected LOGINACK");
    assert!(login_resp.contains(&0xAE), "expected FEATUREEXTACK");
    assert!(
        login_resp
            .windows(5)
            .any(|w| w == [0x02, 0x00, 0x00, 0x00, 0x00]),
        "expected FEDAUTH ack"
    );
    assert!(
        login_resp
            .windows(6)
            .any(|w| w == [0x04, 0x01, 0x00, 0x00, 0x00, 0x01]),
        "expected COLUMNENCRYPTION ack"
    );

    let who_resp = exec_sql(&mut s_jwt, "SELECT SUSER_SNAME();").await;
    assert!(contains_utf16(&who_resp, "alice@contoso.com"), "expected JWT upn from SUSER_SNAME()");

    // 2. Always Encrypted DDL & catalog views
    let ae_ddl = exec_sql(
        &mut s_jwt,
        "CREATE COLUMN MASTER KEY CmkHsm WITH (KEY_STORE_PROVIDER_NAME = N'MSSQL_CERTIFICATE_STORE', KEY_PATH = N'CurrentUser/My/THUMB1');
         CREATE COLUMN ENCRYPTION KEY CekPay WITH VALUES (COLUMN_MASTER_KEY = CmkHsm, ALGORITHM = N'RSA_OAEP', ENCRYPTED_VALUE = 0x01020304AABB);
         CREATE TABLE dbo.Payroll (
             Id INT PRIMARY KEY,
             SSN NVARCHAR(20) ENCRYPTED WITH (
                 COLUMN_ENCRYPTION_KEY = CekPay,
                 ENCRYPTION_TYPE = DETERMINISTIC,
                 ALGORITHM = 'AEAD_AES_256_CBC_HMAC_SHA_256'
             ) NOT NULL
         );
         SELECT COUNT(*) FROM sys.column_master_keys;
         SELECT COUNT(*) FROM sys.column_encryption_keys;
         SELECT encryption_type FROM sys.columns WHERE name = N'SSN';
         DROP TABLE dbo.Payroll;
         DROP COLUMN ENCRYPTION KEY CekPay;
         DROP COLUMN MASTER KEY CmkHsm;",
    )
    .await;
    assert!(extract_errors(&ae_ddl).is_empty(), "Always Encrypted error: {:?}", extract_errors(&ae_ddl));
    assert_eq!(parse_single_int_rows(&ae_ddl, true), vec![1, 1, 1]);
    drop(s_jwt);

    // 3. Expired, wrong-audience, and tampered-signature JWTs are rejected with Msg 18456.
    let expired_jwt = encode(
        &Header::new(Algorithm::HS256),
        &TestClaims {
            sub: "sub-1",
            upn: "bob@contoso.com",
            iss: issuer,
            aud: audience,
            exp: now.saturating_sub(120),
        },
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap();
    let wrong_aud_jwt = encode(
        &Header::new(Algorithm::HS256),
        &TestClaims {
            sub: "sub-2",
            upn: "bob@contoso.com",
            iss: issuer,
            aud: "https://wrong.audience/",
            exp: now + 300,
        },
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap();
    let bad_sig_jwt = encode(
        &Header::new(Algorithm::HS256),
        &TestClaims {
            sub: "sub-3",
            upn: "mallory@contoso.com",
            iss: issuer,
            aud: audience,
            exp: now + 300,
        },
        &EncodingKey::from_secret(b"attacker-wrong-secret"),
    )
    .unwrap();

    for (label, tok) in [
        ("expired", expired_jwt),
        ("wrong_aud", wrong_aud_jwt),
        ("bad_sig", bad_sig_jwt),
    ] {
        let (_, resp) = tds_handshake(addr, "bob", "", "master", false, Some(&tok)).await;
        assert!(!resp.contains(&0xAD), "{label} JWT must not receive LOGINACK");
        let errs = extract_errors(&resp);
        assert!(
            errs.iter().any(|(n, _)| *n == 18456),
            "{label} JWT expected Msg 18456, got {errs:?}"
        );
    }

    let _ = stx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tde_live_aes256_vfs_ciphertext_on_disk_and_restart() {
    let base = std::env::temp_dir().join(format!("pockettsql_tdevfs_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let db_dir = base.join("data");
    std::fs::create_dir_all(&db_dir).unwrap();

    let marker_before = "SUPER_SECRET_SSN_987654321";
    let marker_after = "AFTER_ENCRYPT_MARKER_XYZ_777";

    let (stx1, srx1) = tokio::sync::watch::channel(false);
    let (addr1, _, h1) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(db_dir.clone()),
            sa_password: Some("SecPass!2026".into()),
            tde_master_key: Some("LiveVfsRootKey!2026".into()),
            wal_checkpoint_interval: None,
            ..Default::default()
        },
        srx1,
    )
    .await
    .unwrap();

    let (mut c1, lresp) = tds_handshake(addr1, "sa", "SecPass!2026", "master", false, None).await;
    assert!(lresp.contains(&0xAD));
    let setup = format!(
        "CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'Dmk1!';
         CREATE CERTIFICATE LiveCert WITH SUBJECT = 'Live VFS';
         CREATE DATABASE LiveVfsDb;
         GO
         USE LiveVfsDb;
         CREATE TABLE dbo.Secrets (Id INT PRIMARY KEY, Val NVARCHAR(100) NOT NULL);
         INSERT INTO dbo.Secrets VALUES (1, N'{marker_before}');
         CREATE DATABASE ENCRYPTION KEY WITH ALGORITHM = AES_256 ENCRYPTION BY SERVER CERTIFICATE LiveCert;
         ALTER DATABASE LiveVfsDb SET ENCRYPTION ON;
         INSERT INTO dbo.Secrets VALUES (2, N'{marker_after}');
         SELECT COUNT(*) FROM dbo.Secrets;"
    );
    let resp = exec_sql(&mut c1, &setup).await;
    assert!(extract_errors(&resp).is_empty(), "setup err: {:?}", extract_errors(&resp));
    assert_eq!(parse_single_int_rows(&resp, false), vec![2]);
    drop(c1);
    let _ = stx1.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), h1).await;

    // Inspect raw .db (and any -wal) bytes on disk: plaintext markers and SQLite magic MUST NOT appear!
    let db_file = db_dir.join("livevfsdb.db");
    let raw_db = std::fs::read(&db_file).expect("livevfsdb.db must exist");
    assert!(
        !raw_db.starts_with(b"SQLite format 3"),
        "Encrypted .db must not expose plaintext SQLite header"
    );
    assert!(
        !raw_db
            .windows(marker_before.len())
            .any(|w| w == marker_before.as_bytes()),
        "Plaintext marker_before leaked in live .db file on disk"
    );
    assert!(
        !raw_db
            .windows(marker_after.len())
            .any(|w| w == marker_after.as_bytes()),
        "Plaintext marker_after leaked in live .db file on disk"
    );
    let wal_file = db_dir.join("livevfsdb.db-wal");
    if wal_file.exists() {
        let raw_wal = std::fs::read(&wal_file).unwrap();
        assert!(
            !raw_wal
                .windows(marker_after.len())
                .any(|w| w == marker_after.as_bytes()),
            "Plaintext marker_after leaked in live -wal file on disk"
        );
    }

    // Restart WITHOUT --tde-master-key: opening LiveVfsDb must fail with Msg 33111.
    let (stx2, srx2) = tokio::sync::watch::channel(false);
    let (addr2, _, h2) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(db_dir.clone()),
            sa_password: Some("SecPass!2026".into()),
            tde_master_key: None,
            wal_checkpoint_interval: None,
            ..Default::default()
        },
        srx2,
    )
    .await
    .unwrap();
    let (_, bad_login) = tds_handshake(addr2, "sa", "SecPass!2026", "LiveVfsDb", false, None).await;
    let errs2 = extract_errors(&bad_login);
    assert!(
        errs2.iter().any(|(n, _)| *n == 33111),
        "Expected Msg 33111 when opening encrypted DB without key, got {errs2:?}"
    );
    let _ = stx2.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), h2).await;

    // Restart WITH matching --tde-master-key: LiveVfsDb opens & reads both rows cleanly.
    let (stx3, srx3) = tokio::sync::watch::channel(false);
    let (addr3, _, h3) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(db_dir.clone()),
            sa_password: Some("SecPass!2026".into()),
            tde_master_key: Some("LiveVfsRootKey!2026".into()),
            wal_checkpoint_interval: None,
            ..Default::default()
        },
        srx3,
    )
    .await
    .unwrap();
    let (mut c3, ok_login) = tds_handshake(addr3, "sa", "SecPass!2026", "LiveVfsDb", false, None).await;
    assert!(ok_login.contains(&0xAD), "expected LOGINACK after restart with valid key");
    let sel_resp = exec_sql(&mut c3, "SELECT COUNT(*), Val FROM dbo.Secrets GROUP BY Val;").await;
    assert!(extract_errors(&sel_resp).is_empty(), "{:?}", extract_errors(&sel_resp));
    assert!(contains_utf16(&sel_resp, marker_before));
    assert!(contains_utf16(&sel_resp, marker_after));

    drop(c3);
    let _ = stx3.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), h3).await;
    let _ = std::fs::remove_dir_all(&base);
}

const TEST_RSA_N1: &str = "uY7-jWQJXWrfiRWCLkVxnaWctyTGOUbVvdcU9l0lmh9KRIxfjSdNAQaeDWjH8y-5jxm8RZpma46ZfmEGU5CL7CUt6EnSfXaFRxrfQoxzSq93l7hMuRIp824G1YdcHBFfzGpdc-U3UYWw-Abkdpz57vYy4T4-erVzQYOwNGp5hi_D7Fc7X-Ev7DtVAGF_Mg7HhiACWJNkyia4JDY24D4H2djYRjrtRxOopEfUHLj4EuiqhGLvI80xLagHOKId71su6Dt4ZnNOue0ql1wUvLQeASAUfmC-d_wz5jNxk4wc5717TffP1gFUV0U8yyVxBO28g5fyv89Li3komDe5IY2xQw";
const TEST_RSA_PEM1: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC5jv6NZAldat+J\nFYIuRXGdpZy3JMY5RtW91xT2XSWaH0pEjF+NJ00BBp4NaMfzL7mPGbxFmmZrjpl+\nYQZTkIvsJS3oSdJ9doVHGt9CjHNKr3eXuEy5EinzbgbVh1wcEV/Mal1z5TdRhbD4\nBuR2nPnu9jLhPj56tXNBg7A0anmGL8PsVztf4S/sO1UAYX8yDseGIAJYk2TKJrgk\nNjbgPgfZ2NhGOu1HE6ikR9QcuPgS6KqEYu8jzTEtqAc4oh3vWy7oO3hmc0657SqX\nXBS8tB4BIBR+YL53/DPmM3GTjBznvXtN98/WAVRXRTzLJXEE7byDl/K/z0uLeSiY\nN7khjbFDAgMBAAECggEAEWeDIrnmUvfKPa5hxntG+9VjzJ3LZeXp+GNrGOyFsV4L\n9kAAWln8VANN4c4ZKwsn6W8thI3F24LFjOAG2uGs7hpSov4Bmzj5qUCw/in0SmYI\n3pcvwxAcFTQVugN3NT6/8IlteIhgVuomPi1PUnzIyIwZG51d+N56EAQNC+2MtnQt\ni901QmafO0AJNb0+z4AYbeDSaXKDYZo8gabmWtpLdqENq8ZDyLMNTvYhf/1rL8uQ\n4+yf1JHc95LVJKYK1IRl1FzyMBX70h5XXDeZjphwZP7/wPRPTUQBia6dvfOBgm1y\nDOvuxxQlcS/cgeGIQRikMuVhePpc2f9IOkGt6tKZQQKBgQDj/c7DNUQFzQ0ng1Ph\nhYaiqlYMsHim4dTJeVQ8TtVHxHuEwximZJtZwe9Jg9lGA8gFYi3LNGUmzxqOAagJ\nAAmcYsk/Pce6vWqxemm5Z6g6yA71JtOhxMeJI21exqoR9l2FzWHHtpnU/+FTpQFj\n3E4FPyXuSwhGG9BPbB0DA0QKowKBgQDQWrLm4PJOEWJiDjadWfN4Mac2575AoWmK\njevulYv4TyXskdZ1Emll/1A8DBIp3d7GDjIm7PZIMip98UDRpxgrVOVaOYekJBEi\nLIYrQ6NwYse12pFkGXnu3ZZpkVGCwxuOSZJryCiMUjanZnDsxffTxdD/UZfX0YXb\nJhx0C9vI4QKBgQDQMYdMDyoMuhDXEj/Y4xvtEur9L3Edw3+Sc68OW1a78Jpyw82Q\ntLKAJm6ijToti2puMBdtRm1QITM4lh6iCVy9aCAqFfp7dlkltIky+4tOEj5Gc6wy\nPwWPH8DSGUxYlscUVlaCDycusHNM9JLuY9EDTYUPs4jcrK1uuWVMyQCrTQKBgQCJ\n9FPaPP0Spb4PkLumqgVkAvRljUHSR027WMbrnQclbTp+Df4CXCN/TnJQn+ly4R38\n4y9fyKw1F0o9Q30Yk9uT7U1C1S6zhtH1X6eig9F2u2DiTwrPTXMHrp5F3dsrioX3\nS01wogH/DvxzEIgareWuyZ7dPqgcVPWdKfnS+HsY4QKBgC3eUhjPOdpOEBJGOWZ0\nD1G1x20RD94wGamgAet6BtP3V9D69oVGeN3a4EM3olY0ST3ek7DPqmBNAVQnVE3A\nKyJ5Hz8cyXQABXyvhQd7beuX81G9wFC6teTaA6isqGajK+aQZMYBx4lKTk7L8kdl\njR8f3b5tJv38mHw6IzSlSFBl\n-----END PRIVATE KEY-----";

const TEST_RSA_N2: &str = "utRWidz-ublSOxwOp3QTc3-6Lz8kBzPRfl0cH0w3qoQA6qD_XVXU1LHvwzN0T7AQJvWxl664EaSUycBNukvLQ-KasH-tBsfkNNzdiislWmpyRkDVoZu32oDBLP5uAZvKPh9BvUqkmG00V4ArnMSLD8JsHhRsRaxsm2R2agSfeuFBOeqwxAs7DOLnAdIYp--jwti3ZyvGLC0zT6r9ba0jqJ3xYet_Ubj5SuqoSVAgaVxV4mSoOZrg1y3KiB-YTV6V3YhYpsf-aDqrv7P3UrC85B_ZE7V3vV3gdQekYFuhf1NYQOGqSj04n6uIH9FUIuz9-iysAQffAxJnr4FK9FoXLw";
const TEST_RSA_PEM2: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC61FaJ3P65uVI7\nHA6ndBNzf7ovPyQHM9F+XRwfTDeqhADqoP9dVdTUse/DM3RPsBAm9bGXrrgRpJTJ\nwE26S8tD4pqwf60Gx+Q03N2KKyVaanJGQNWhm7fagMEs/m4Bm8o+H0G9SqSYbTRX\ngCucxIsPwmweFGxFrGybZHZqBJ964UE56rDECzsM4ucB0hin76PC2LdnK8YsLTNP\nqv1trSOonfFh639RuPlK6qhJUCBpXFXiZKg5muDXLcqIH5hNXpXdiFimx/5oOqu/\ns/dSsLzkH9kTtXe9XeB1B6RgW6F/U1hA4apKPTifq4gf0VQi7P36LKwBB98DEmev\ngUr0WhcvAgMBAAECggEAUVTyv113fn6Qr67NKlS7ywIFmV/RXVlPj8UU4wMZEKAa\njgm8YXNmDZnQmJejwLUSswMuZqvm8bdGFnYi4EDyogDZ+o/6UQNf8ytbPjT+M9g3\nGyJKXeoeJX77mYzBcu3RIy4UPkVqVfjkWlsvoTVmnFu1GXsmj0Y6mYMokYqlqqX5\nISFG4AnHAkiH9250LwYPM71q8wBh/xcIMjpcM4vxF4/ifiumSnjwcC3RcY1Y1bMW\nBuff7ZdnUHCKV9LjnGrx3ngVBFdHcdUiPDFcjgtvzJiCKPrOyL/lizbmKqSBHdt2\nm2idNjphSy0GmKy8huZJchggRSKWqdhUVoB6bv2BQQKBgQD24WeZPf00JOeJFmNy\nz+y1vs3feA1k1On5QZ85+POE4zYH4MRyK8dbhVJ9tU4KDID+L/GO5QRg8Z+ojOWS\nKAgclkr0dYBBXiGyCMJ0Y1LmwiSf7cqdqMQTIv3n9nIY2aXSGvw3lN/ELcsu3N5l\n5L1psP0DzVvwK7stknVc70w7XwKBgQDBuxFnXyRXqajUtGfr6OV/ChWopHy2qTZ9\n02AbH4QeDHs4t745eUrDkvdkLC7uVW2IhzyJGmCChKp6/YfX0MDRvU6fyZXgmTY+\nq1YAomDRICFQ3AHJ/KMBdi1meW31qoAG1MTxOGkbKtfYJIAjGOMAHr9mwmN8l8jz\nBZV1rbGGMQKBgEO9KS3U4mqyTY1BxVu1TV+40MgmKpamDOTFaqj/c+HcbfDPbVde\nR78G39F6M8VyFNqp0P/COudWpNYcgskNjtw5KKvWqbBF4bz1xlUlA5QpZN804clM\nizAtA7nn1vqWjXcOzHF7ucIcRom/NI6EqqwbUfD/IeDOPveMHgO37RTFAoGBALHT\nADqefkFpHeuAXROSB3YAz7ioo0EXOUltyH2dBCyA0GpTXmxrBVFXiXWNiNaD27LC\nT7KZX5TuKX4TUamrmBHtbkoFQ2mRuNT1eE/EvJG4qFwMVigNmaIx06KIO4KQKkwa\n6VtxqCijvtRLTMLqiRMHJjEwpRksSeuoaHRIJvdBAoGBAMj6ofhfAl0Yot0l8cBS\nVf54vAMZ9RqPQtNnhdsCgQpwq4tjTRjjZKpic/DGU1FdXQqJFJWNSOCmFSIQmsW4\nzSqTVNmOF8LMLQpQG0Ei6bYMzMQyPQ0bOerjSGou/QDobr1WTIa9H+TS/H0kwOng\nfv/CmqIid/rQyedERuIgjk6+\n-----END PRIVATE KEY-----";

fn build_login7_two_step_fedauth(db: &str) -> Vec<u8> {
    let mut fixed = vec![0u8; 94];
    fixed[8..12].copy_from_slice(&4096_u32.to_le_bytes());
    fixed[27] |= 0x10; // fExtension
    let mut tail = Vec::new();
    let mut append_utf16 = |off_slot: usize, text: &str| {
        let off = (94 + tail.len()) as u16;
        let cch = text.encode_utf16().count() as u16;
        for u in text.encode_utf16() {
            tail.extend_from_slice(&u.to_le_bytes());
        }
        fixed[off_slot..off_slot + 2].copy_from_slice(&off.to_le_bytes());
        fixed[off_slot + 2..off_slot + 4].copy_from_slice(&cch.to_le_bytes());
    };
    append_utf16(48, "jwks_test_client");
    append_utf16(68, db);

    let dw_off_slot = (94 + tail.len()) as u16;
    fixed[56..58].copy_from_slice(&dw_off_slot.to_le_bytes());
    fixed[58..60].copy_from_slice(&4_u16.to_le_bytes());
    let ext_start = (94 + tail.len() + 4) as u32;
    tail.extend_from_slice(&ext_start.to_le_bytes());
    tail.push(0x02); // FEDAUTH FeatureExt
    tail.extend_from_slice(&1_u32.to_le_bytes());
    tail.push(0x05); // ADAL two-step + fFedAuthEcho
    tail.push(0xFF);
    let total = (94 + tail.len()) as u32;
    fixed[0..4].copy_from_slice(&total.to_le_bytes());
    fixed.extend_from_slice(&tail);
    fixed
}

fn build_fedauth_token_msg(jwt: &str) -> Vec<u8> {
    let tok_bytes = encode_utf16le(jwt);
    let total_len = (4 + tok_bytes.len()) as u32;
    let mut out = Vec::with_capacity(8 + tok_bytes.len());
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&(tok_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&tok_bytes);
    out
}

async fn two_step_fedauth_handshake(addr: SocketAddr, jwt: &str) -> (TcpStream, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    // PRELOGIN with ENCRYPT_OFF + FEDAUTHREQUIRED (0x06 = 1)
    let pl = vec![
        0x01, 0x00, 0x0B, 0x00, 0x01,
        0x06, 0x00, 0x0C, 0x00, 0x01,
        0xFF, ENCRYPT_OFF, 0x01,
    ];
    write_tds_message(&mut s, PacketType::PreLogin, 0, 4096, &pl)
        .await
        .unwrap();
    let (_, _, pl_resp) = read_tds_message(&mut s).await.unwrap().unwrap();
    assert!(pl_resp.contains(&0x06));

    let l7 = build_login7_two_step_fedauth("master");
    write_tds_message(&mut s, PacketType::Login7, 0, 4096, &l7)
        .await
        .unwrap();
    let (_, _, info_pkt) = read_tds_message(&mut s).await.unwrap().unwrap();
    assert_eq!(info_pkt[0], 0xEE, "Expected FEDAUTHINFO (0xEE) token");
    assert!(contains_utf16(&info_pkt, "https://sts.local/contoso"));
    assert!(contains_utf16(&info_pkt, "pockettsql/contoso"));

    let tok_msg = build_fedauth_token_msg(jwt);
    write_tds_message(&mut s, PacketType::FedAuthToken, 0, 4096, &tok_msg)
        .await
        .unwrap();
    let (_, _, final_resp) = read_tds_message(&mut s).await.unwrap().unwrap();
    (s, final_resp)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn entra_two_step_fedauthinfo_and_jwks_key_rotation() {
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let jwks_keys: Arc<parking_lot::RwLock<Vec<serde_json::Value>>> = Arc::new(
        parking_lot::RwLock::new(vec![serde_json::json!({
            "kty": "RSA",
            "use": "sig",
            "kid": "kid-1",
            "n": TEST_RSA_N1,
            "e": "AQAB"
        })]),
    );

    let jwks_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jwks_addr = jwks_listener.local_addr().unwrap();
    let keys_srv = Arc::clone(&jwks_keys);
    let (jstop_tx, mut jstop_rx) = tokio::sync::watch::channel(false);
    let jwks_srv = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = jstop_rx.changed() => break,
                acc = jwks_listener.accept() => {
                    let Ok((mut sock, _)) = acc else { break };
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = serde_json::json!({ "keys": *keys_srv.read() }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        }
    });

    let issuer = "https://sts.local/contoso";
    let audience = "pockettsql/contoso";
    let (stx, srx) = tokio::sync::watch::channel(false);
    let (addr, _, handle) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Memory,
            sa_password: Some("SecPass!2026".into()),
            wal_checkpoint_interval: None,
            fedauth: Some(FedAuthConfig {
                issuer: Some(issuer.into()),
                audience: Some(audience.into()),
                jwks_url: Some(format!("http://{jwks_addr}/.well-known/jwks.json")),
                spn: Some(audience.into()),
                sts_url: Some(issuer.into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        srx,
    )
    .await
    .unwrap();

    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as usize;
    let mut hdr1 = Header::new(Algorithm::RS256);
    hdr1.kid = Some("kid-1".into());
    let jwt1 = encode(
        &hdr1,
        &TestClaims {
            sub: "sub-1",
            upn: "kid1.user@contoso.com",
            iss: issuer,
            aud: audience,
            exp: now + 300,
        },
        &EncodingKey::from_rsa_pem(TEST_RSA_PEM1.as_bytes()).unwrap(),
    )
    .unwrap();

    let (mut s1, r1) = two_step_fedauth_handshake(addr, &jwt1).await;
    assert!(r1.contains(&0xAD), "Expected LOGINACK with kid-1 via 2-step FEDAUTHINFO");
    let who1 = exec_sql(&mut s1, "SELECT SUSER_SNAME();").await;
    assert!(contains_utf16(&who1, "kid1.user@contoso.com"));
    drop(s1);

    // Live JWKS key rotation to kid-2 without restarting pockettsql-server!
    *jwks_keys.write() = vec![serde_json::json!({
        "kty": "RSA",
        "use": "sig",
        "kid": "kid-2",
        "n": TEST_RSA_N2,
        "e": "AQAB"
    })];

    let mut hdr2 = Header::new(Algorithm::RS256);
    hdr2.kid = Some("kid-2".into());
    let jwt2 = encode(
        &hdr2,
        &TestClaims {
            sub: "sub-2",
            upn: "kid2.rotated@contoso.com",
            iss: issuer,
            aud: audience,
            exp: now + 300,
        },
        &EncodingKey::from_rsa_pem(TEST_RSA_PEM2.as_bytes()).unwrap(),
    )
    .unwrap();

    let (mut s2, r2) = two_step_fedauth_handshake(addr, &jwt2).await;
    assert!(r2.contains(&0xAD), "Expected LOGINACK with rotated kid-2");
    let who2 = exec_sql(&mut s2, "SELECT SUSER_SNAME();").await;
    assert!(contains_utf16(&who2, "kid2.rotated@contoso.com"));
    drop(s2);

    // Unknown kid-3 must fail with Msg 18456.
    let mut hdr3 = Header::new(Algorithm::RS256);
    hdr3.kid = Some("kid-unknown".into());
    let jwt3 = encode(
        &hdr3,
        &TestClaims {
            sub: "sub-3",
            upn: "bad@contoso.com",
            iss: issuer,
            aud: audience,
            exp: now + 300,
        },
        &EncodingKey::from_rsa_pem(TEST_RSA_PEM2.as_bytes()).unwrap(),
    )
    .unwrap();
    let (_, r3) = two_step_fedauth_handshake(addr, &jwt3).await;
    assert!(!r3.contains(&0xAD));
    assert!(extract_errors(&r3).iter().any(|(n, _)| *n == 18456));

    let _ = jstop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), jwks_srv).await;
    let _ = stx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}
