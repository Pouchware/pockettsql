use std::net::SocketAddr;
use std::time::{Duration, Instant};

use pockettsql_parser::parse_batches;
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_options};
use pockettsql_tds::bulk::parse_bulk_load_payload;
use pockettsql_tds::login7::parse_login7;
use pockettsql_tds::packet::{PacketHeader, PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::{ENCRYPT_OFF, parse_prelogin};
use pockettsql_tds::rpc::parse_rpc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct Rng64(u64);

impl Rng64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = (self.next() as usize) % (max_len + 1);
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push((self.next() & 0xFF) as u8);
        }
        out
    }
}

#[test]
fn deterministic_fuzz_parser_and_tds_no_panic_50k() {
    let mut rng = Rng64(0x9E37_79B9_7F4A_7C15);
    let tokens = [
        "SELECT", "FROM", "WHERE", "JOIN", "CREATE", "TABLE", "DROP", "BACKUP", "RESTORE",
        "DATABASE", "DISK", "WITH", "REPLACE", "GO", "BEGIN", "TRY", "CATCH", "DECLARE", "@x",
        "INT", "NVARCHAR", "JSON", "VECTOR", "(", ")", ",", ";", "'abc'", "N'xyz'", "123",
        "UNION", "ORDER", "BY", "GROUP", "HAVING", "OVER", "WINDOW", "EXEC", "||", "+", "-",
        "*", "/", "--", "/*", "*/", "[", "]",
    ];

    let started = Instant::now();
    for i in 0..50_000 {
        let raw = rng.gen_bytes(160);
        if raw.len() >= 8 {
            let mut hdr = [0u8; 8];
            hdr.copy_from_slice(&raw[..8]);
            let _ = PacketHeader::from_bytes(&hdr);
        }
        let _ = parse_prelogin(&raw);
        let _ = parse_login7(&raw);
        let _ = parse_rpc(&raw);
        let _ = parse_bulk_load_payload(&raw, false);
        let _ = parse_bulk_load_payload(&raw, true);

        if i % 2 == 0 {
            let n_toks = 1 + (rng.next() as usize % 20);
            let mut sql = String::new();
            for _ in 0..n_toks {
                sql.push_str(tokens[rng.next() as usize % tokens.len()]);
                sql.push(' ');
            }
            let _ = parse_batches(&sql);
        } else {
            let s = String::from_utf8_lossy(&raw);
            let _ = parse_batches(&s);
        }
    }
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "Fuzz loop unexpectedly slow: {:?}",
        started.elapsed()
    );
}

fn build_prelogin_packet() -> Vec<u8> {
    vec![0x01, 0x00, 0x06, 0x00, 0x01, 0xFF, ENCRYPT_OFF]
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
    append_utf16(48, "fuzz-dos-test", false);
    append_utf16(68, db, false);

    let total_len = (94 + tail.len()) as u32;
    fixed[0..4].copy_from_slice(&total_len.to_le_bytes());
    fixed.extend_from_slice(&tail);
    fixed
}

async fn send_sql_and_expect_ok(addr: SocketAddr) {
    let mut sock = TcpStream::connect(addr).await.unwrap();
    write_tds_message(&mut sock, PacketType::PreLogin, 0, 4096, &build_prelogin_packet())
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();
    let login = build_login7("sa", "", "master");
    write_tds_message(&mut sock, PacketType::Login7, 0, 4096, &login)
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();

    let mut batch = Vec::new();
    batch.extend_from_slice(&4_u32.to_le_bytes());
    for u in "SELECT 123".encode_utf16() {
        batch.extend_from_slice(&u.to_le_bytes());
    }
    write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &batch)
        .await
        .unwrap();
    let (pt, _, payload) = read_tds_message(&mut sock).await.unwrap().unwrap();
    assert_eq!(pt, PacketType::TabularResult);
    assert!(payload.contains(&0x81));
    assert!(payload.contains(&0xD1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_tcp_dos_malformed_oversized_and_slowloris_do_not_harm_server() {
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let (bound, _health, srv_handle) = start_server_with_options(ServerOptions {
        addr,
        storage: ServerStorage::Memory,
        max_message_bytes: 64 * 1024,
        handshake_timeout: Duration::from_millis(150),
        ..Default::default()
    })
    .await
    .unwrap();

    // 1. Packet header claiming length = 4 (< 8) must be rejected cleanly
    {
        let mut bad = TcpStream::connect(bound).await.unwrap();
        let hdr = [0x12_u8, 0x01, 0x00, 0x04, 0x00, 0x00, 0x01, 0x00];
        bad.write_all(&hdr).await.unwrap();
        let mut tmp = [0u8; 64];
        let res = tokio::time::timeout(Duration::from_secs(2), bad.read(&mut tmp))
            .await
            .unwrap();
        assert!(matches!(res, Ok(0) | Err(_)));
    }

    // 2. Oversized multi-packet TDS message (> 64 KiB cap) must be rejected before full read
    {
        let mut big = TcpStream::connect(bound).await.unwrap();
        let chunk_body = vec![0x41_u8; 32 * 1024];
        for i in 0..3 {
            let len = (8 + chunk_body.len()) as u16;
            let mut pkt = Vec::with_capacity(len as usize);
            pkt.push(PacketType::PreLogin as u8);
            pkt.push(if i == 2 { 0x01 } else { 0x00 });
            pkt.extend_from_slice(&len.to_be_bytes());
            pkt.extend_from_slice(&[0x00, 0x00, (i + 1) as u8, 0x00]);
            pkt.extend_from_slice(&chunk_body);
            if big.write_all(&pkt).await.is_err() {
                break;
            }
        }
        let mut tmp = [0u8; 64];
        let res = tokio::time::timeout(Duration::from_secs(2), big.read(&mut tmp))
            .await
            .unwrap();
        assert!(matches!(res, Ok(0) | Err(_)));
    }

    // 3. Random garbage bytes must not panic or hang server
    {
        let mut junk = TcpStream::connect(bound).await.unwrap();
        let _ = junk.write_all(&[0x99, 0xAA, 0xBB, 0xCC, 0x00, 0x01]).await;
        let mut tmp = [0u8; 64];
        let res = tokio::time::timeout(Duration::from_secs(2), junk.read(&mut tmp))
            .await
            .unwrap();
        assert!(matches!(res, Ok(0) | Err(_)));
    }

    // 4. Slowloris: silent socket without PRELOGIN hits handshake_timeout (150ms)
    {
        let mut idle = TcpStream::connect(bound).await.unwrap();
        let mut tmp = [0u8; 16];
        let res = tokio::time::timeout(Duration::from_secs(5), idle.read(&mut tmp))
            .await
            .unwrap();
        assert!(matches!(res, Ok(0) | Err(_)));
    }

    // 5. Server must still serve healthy requests immediately afterward
    send_sql_and_expect_ok(bound).await;

    srv_handle.abort();
}
