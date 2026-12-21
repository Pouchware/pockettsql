use super::*;
use crate::packet::PacketHeader;
use tokio::io::AsyncWriteExt;

async fn ignored(client: &mut TdsClient, ty: PacketType, payload: &[u8], split: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut packet_id = 1;
    let mut packet = |status, body: &[u8]| {
        bytes.extend_from_slice(
            &PacketHeader {
                packet_type: ty,
                status,
                length: (8 + body.len()).try_into().unwrap(),
                spid: 0,
                packet_id,
                window: 0,
            }
            .to_bytes(),
        );
        bytes.extend_from_slice(body);
        packet_id += 1;
    };
    if split {
        packet(0, payload);
        packet(3, &[]);
    } else {
        packet(3, payload);
    }
    for part in bytes.chunks(4096) {
        client.stream.write_all(part).await.unwrap();
        client.stream.flush().await.unwrap();
    }
    let mut response = Vec::new();
    let got = tokio::time::timeout(
        Duration::from_secs(5),
        read_tds_message_into(
            &mut client.stream,
            &mut client.read_buf,
            4096,
            &mut response,
        ),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(got.0, PacketType::TabularResult);
    response
}

async fn probe(cfg: TdsClientConfig) -> Vec<(Vec<u8>, Vec<Vec<SqlValue>>)> {
    let mut client = TdsClient::connect(cfg).await.unwrap();
    client
        .query("CREATE TABLE #ignore_probe(k int)")
        .await
        .unwrap();
    let mut events = Vec::new();
    for split in [true, false] {
        let mut sql = Vec::new();
        build_sql_batch_into("INSERT INTO #ignore_probe VALUES(7)", &mut sql);
        if split {
            while sql.len() < 4088 {
                sql.extend_from_slice(&[b' ', 0]);
            }
        }
        let reply = ignored(&mut client, PacketType::SqlBatch, &sql, split).await;
        let rows = client
            .query("SELECT k FROM #ignore_probe ORDER BY k")
            .await
            .unwrap()
            .rows;
        events.push((reply, rows));
    }
    // Cancel a valid sp_executesql carrying a write, then an armed bulk
    // operation. A subsequent ordinary batch must see no published rows.
    let mut sql = Vec::new();
    build_sql_batch_into("INSERT INTO #ignore_probe VALUES(9)", &mut sql);
    let mut rpc = sql[..22].to_vec();
    rpc.extend_from_slice(&[
        0xff, 0xff, 10, 0, 0, 0, 0, 0, 0xe7, 0x40, 0x1f, 9, 4, 0xd0, 0, 0x34,
    ]);
    rpc.extend_from_slice(&u16::try_from(sql.len() - 22).unwrap().to_le_bytes());
    rpc.extend_from_slice(&sql[22..]);
    let reply = ignored(&mut client, PacketType::Rpc, &rpc, false).await;
    let rows = client
        .query("SELECT k FROM #ignore_probe ORDER BY k")
        .await
        .unwrap()
        .rows;
    events.push((reply, rows));
    client
        .query("INSERT BULK #ignore_probe(k int)")
        .await
        .unwrap();
    let bulk = [
        0x81, 1, 0, 0, 0, 0, 0, 1, 0, 0x26, 4, 1, b'k', 0, 0xd1, 4, 11, 0, 0, 0, 0xfd, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let reply = ignored(&mut client, PacketType::BulkLoad, &bulk, false).await;
    let rows = client
        .query("SELECT k FROM #ignore_probe ORDER BY k")
        .await
        .unwrap()
        .rows;
    events.push((reply, rows));
    events
}

#[tokio::test]
async fn ignored_events_never_publish_rows() {
    let expected = if let Ok(addr) = std::env::var("MSSQL_ORACLE_ADDR") {
        let (host, port) = addr.rsplit_once([',', ':']).unwrap();
        let events = probe(TdsClientConfig {
            host: host.to_owned(),
            port: port.parse().unwrap(),
            password: std::env::var("MSSQL_ORACLE_PASSWORD").unwrap(),
            encrypt: TdsEncryptMode::Require,
            trust_server_certificate: true,
            ..Default::default()
        })
        .await;
        eprintln!("live response: {events:?}");
        events
    } else {
        assert!(std::env::var_os("MSSQL_ORACLE_REQUIRED").is_none());
        let mut events = vec![(vec![0xfd, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], vec![]); 4];
        // Bulk DONE.CurCmd captured on SQL Server 2022 and 2025.
        events[3].0[3] = 0xfd;
        events
    };
    assert!(expected.iter().all(|(_, rows)| rows.is_empty()));
    let db = pockettsql_catalog::Instance::in_memory().unwrap();
    let engine = pockettsql_engine::Engine::new(db);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        crate::conn::handle_connection(tcp, engine, None)
            .await
            .unwrap();
    });
    let actual = probe(TdsClientConfig {
        port,
        encrypt: TdsEncryptMode::Disable,
        ..Default::default()
    })
    .await;
    server.await.unwrap();
    assert_eq!(actual, expected);
}
