use std::sync::Arc;
use std::time::Duration;

use pockettsql_catalog::{
    FileIoPolicy, Instance, SessionRuntimeInfo, StorageConfig, prune_expired_retention,
};
use pockettsql_engine::Engine;
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_shutdown};
use pockettsql_types::ExecOutput;
use parking_lot::RwLock;
use tokio::net::TcpStream;

use pockettsql_tds::login7::decode_utf16le;
use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::ENCRYPT_OFF;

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
    append_utf16(48, "diag_linked_test", false);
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

async fn tds_connect(addr: std::net::SocketAddr, pw: &str, db: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    write_tds_message(&mut s, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF))
        .await
        .unwrap();
    let _ = read_tds_message(&mut s).await.unwrap().unwrap();
    let l7 = build_login7("sa", pw, db);
    write_tds_message(&mut s, PacketType::Login7, 0, 4096, &l7)
        .await
        .unwrap();
    let (_, _, resp) = read_tds_message(&mut s).await.unwrap().unwrap();
    assert!(resp.contains(&0xAD), "expected LOGINACK");
    s
}

async fn exec_tds(stream: &mut TcpStream, sql: &str) -> Vec<u8> {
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

#[test]
fn statistics_io_time_showplan_and_query_store_e2e() {
    let inst = Instance::in_memory().unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();
    sess.execute_batch(
        "CREATE DATABASE DiagDb; GO USE DiagDb;
         CREATE TABLE dbo.T (Id INT PRIMARY KEY, Val NVARCHAR(30));
         INSERT INTO dbo.T VALUES (1, N'one'), (2, N'two');",
    )
    .unwrap();

    // 1. STATISTICS IO & TIME emit INFO messages
    let io_time_out = sess
        .execute_batch("SET STATISTICS IO ON; SET STATISTICS TIME ON; SELECT Id, Val FROM dbo.T ORDER BY Id;")
        .unwrap();
    let msgs: Vec<String> = io_time_out
        .iter()
        .filter_map(|o| match o {
            ExecOutput::Message(m) => Some(m.message.clone()),
            _ => None,
        })
        .collect();
    assert!(
        msgs.iter().any(|m| m.contains("Table 'T'. Scan count 1, logical reads")),
        "missing STATISTICS IO message: {msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| m.contains("SQL Server Execution Times:")),
        "missing STATISTICS TIME message: {msgs:?}"
    );
    sess.execute_batch("SET STATISTICS IO OFF; SET STATISTICS TIME OFF;")
        .unwrap();

    // 2. SHOWPLAN_TEXT returns plan without executing DML
    let sp_txt = sess
        .execute_batch("SET SHOWPLAN_TEXT ON; GO INSERT INTO dbo.T VALUES (99, N'ghost'); GO SET SHOWPLAN_TEXT OFF;")
        .unwrap();
    let text_plans: Vec<String> = sp_txt
        .iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(rs) if rs.columns.first().map(|c| c.name.as_str()) == Some("StmtText") => {
                Some(
                    rs.rows
                        .iter()
                        .map(|r| r[0].to_display_string())
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            }
            _ => None,
        })
        .collect();
    assert!(
        text_plans.iter().any(|p| p.contains("|--")),
        "expected StmtText plan operators: {text_plans:?}"
    );
    let cnt_after_showplan = sess.execute_batch("SELECT COUNT(*) FROM dbo.T;").unwrap();
    let count_val = cnt_after_showplan
        .iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => rs.rows.first().map(|r| r[0].to_display_string()),
            _ => None,
        })
        .unwrap();
    assert_eq!(count_val, "2", "SHOWPLAN_TEXT must not execute INSERT");

    // 3. SHOWPLAN_XML returns Microsoft SQL Server 2005 XML Showplan
    let sp_xml = sess
        .execute_batch("SET SHOWPLAN_XML ON; GO SELECT Id, Val FROM dbo.T WHERE Id = 1; GO SET SHOWPLAN_XML OFF;")
        .unwrap();
    let xml_doc = sp_xml
        .iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs)
                if rs.columns.first().map(|c| c.name.as_str()) == Some("Microsoft SQL Server 2005 XML Showplan") =>
            {
                rs.rows.first().map(|r| r[0].to_display_string())
            }
            _ => None,
        })
        .expect("expected ShowPlanXML result set");
    assert!(xml_doc.contains("<ShowPlanXML") && xml_doc.contains("<RelOp "), "{xml_doc}");

    // 4. sys.query_store_* views capture executed queries and runtime stats
    let qs = sess
        .execute_batch(
            "SELECT qt.query_sql_text, p.query_plan, rs.count_executions
             FROM sys.query_store_query_text qt
             JOIN sys.query_store_query q ON qt.query_text_id = q.query_text_id
             JOIN sys.query_store_plan p ON q.query_id = p.query_id
             JOIN sys.query_store_runtime_stats rs ON p.plan_id = rs.plan_id
             WHERE qt.query_sql_text LIKE N'%FROM dbo.T%';",
        )
        .unwrap();
    let qs_rows = qs
        .iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs.rows.len()),
            _ => None,
        })
        .unwrap_or(0);
    assert!(qs_rows >= 1, "expected >= 1 query store row");
}

#[test]
fn backup_log_restore_norecovery_stopat_and_ct_cdc_retention_e2e() {
    let dir = std::env::temp_dir().join(format!("pockettsql_log_ret_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let data_dir = dir.join("data");
    let wal_dir = dir.join("wal");
    let backup_dir = dir.join("backup");
    std::fs::create_dir_all(&backup_dir).unwrap();

    let inst = Instance::open_dir(&data_dir).unwrap();
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(backup_dir.clone()),
        bulk_dir: Some(backup_dir.clone()),
    });
    inst.set_wal_archive_dir(Some(wal_dir)).unwrap();
    let eng = Engine::new(Arc::clone(&inst));

    let mut sess = eng.open_session("master", "sa").unwrap();
    let full_bak = backup_dir.join("LogDb_full.bak").to_string_lossy().into_owned();
    let log_bak = backup_dir.join("LogDb_tlog.trn").to_string_lossy().into_owned();
    sess.execute_batch(&format!(
        "CREATE DATABASE LogDb; GO USE LogDb;
         CREATE TABLE dbo.LogRows (Id INT PRIMARY KEY, Label NVARCHAR(20));
         INSERT INTO dbo.LogRows VALUES (1, N'first');
         BACKUP DATABASE LogDb TO DISK = N'{full_bak}';"
    ))
    .unwrap();

    sess.execute_batch("INSERT INTO dbo.LogRows VALUES (2, N'second');")
        .unwrap();
    std::thread::sleep(Duration::from_millis(40));
    let stop_at_str = chrono::Utc::now()
        .naive_utc()
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string();
    std::thread::sleep(Duration::from_millis(40));
    sess.execute_batch(&format!(
        "INSERT INTO dbo.LogRows VALUES (3, N'after_stopat');
         BACKUP LOG LogDb TO DISK = N'{log_bak}';"
    ))
    .unwrap();

    // Restore full with NORECOVERY -> database is in RESTORING state (Msg 927 on open)
    sess.execute_batch(&format!(
        "USE master; RESTORE DATABASE LogDb FROM DISK = N'{full_bak}' WITH REPLACE, NORECOVERY;"
    ))
    .unwrap();
    let open_err = eng.open_session("LogDb", "sa").err().expect("expected Msg 927 while restoring");
    assert_eq!(open_err.number, 927, "unexpected err: {open_err:?}");

    // Roll forward log up to STOPAT with RECOVERY -> brings LogDb online with rows (1, 2) only
    sess.execute_batch(&format!(
        "RESTORE LOG LogDb FROM DISK = N'{log_bak}' WITH STOPAT = N'{stop_at_str}', RECOVERY;"
    ))
    .unwrap();

    let mut verify = eng.open_session("LogDb", "sa").unwrap();
    let out = verify
        .execute_batch("SELECT Id, Label FROM dbo.LogRows ORDER BY Id;")
        .unwrap();
    let rows = out
        .iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(
                rs.rows
                    .iter()
                    .map(|r| r.iter().map(|v| v.to_display_string()).collect::<Vec<_>>())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .unwrap();
    assert_eq!(rows, vec![vec!["1", "first"], vec!["2", "second"]]);

    // CT & CDC retention cleanup
    sess.execute_batch(
        "CREATE DATABASE RetDb; GO USE RetDb;
         ALTER DATABASE RetDb SET CHANGE_TRACKING = ON (CHANGE_RETENTION = 1 MINUTES, AUTO_CLEANUP = ON);
         CREATE TABLE dbo.Tracked (Id INT PRIMARY KEY, V NVARCHAR(20));
         ALTER TABLE dbo.Tracked ENABLE CHANGE_TRACKING;
         EXEC sys.sp_cdc_enable_db;
         EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'Tracked', @role_name = NULL;
         EXEC sys.sp_cdc_change_job @job_type = N'cleanup', @retention = 1;
         INSERT INTO dbo.Tracked VALUES (10, N'old');
         INSERT INTO dbo.Tracked VALUES (11, N'newer');",
    )
    .unwrap();

    let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("RetDb", "sa")));
    let (_, ret_conn) = inst.open_database_connection("RetDb", rt).unwrap();
    // Simulate > 2 minutes passing so the recorded CT/CDC row expires
    let future_ms = chrono::Utc::now().timestamp_millis() + 180_000;
    let (ct_pruned, cdc_pruned) = prune_expired_retention(&ret_conn, future_ms).unwrap();
    assert!(ct_pruned >= 1, "expected CT row pruned, got {ct_pruned}");
    assert!(cdc_pruned >= 1, "expected CDC row pruned, got {cdc_pruned}");
    eng.run_due_agent_jobs().unwrap();

    drop(verify);
    drop(sess);
    drop(ret_conn);
    drop(eng);
    drop(inst);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn linked_server_sp_addlinkedserver_and_4part_query_e2e() {
    let base = std::env::temp_dir().join(format!("pockettsql_linked_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (r_tx, r_rx) = tokio::sync::watch::channel(false);
    let (l_tx, l_rx) = tokio::sync::watch::channel(false);

    let (remote_addr, _, r_handle) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(base.join("remote")),
            sa_password: Some("RemotePass!2026".into()),
            ..Default::default()
        },
        r_rx,
    )
    .await
    .unwrap();

    let (local_addr, _, l_handle) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(base.join("local")),
            sa_password: Some("LocalPass!2026".into()),
            storage_config: StorageConfig::default(),
            ..Default::default()
        },
        l_rx,
    )
    .await
    .unwrap();

    // Populate remote instance
    let mut r_cli = tds_connect(remote_addr, "RemotePass!2026", "master").await;
    let r_setup = exec_tds(
        &mut r_cli,
        "CREATE DATABASE RemoteDb; GO USE RemoteDb;
         CREATE TABLE dbo.Products (Id INT PRIMARY KEY, Title NVARCHAR(40), Price INT NOT NULL);
         INSERT INTO dbo.Products VALUES (10, N'Widget', 250), (20, N'Gadget', 500);",
    )
    .await;
    assert!(extract_errors(&r_setup).is_empty(), "{:?}", extract_errors(&r_setup));

    // Configure Linked Server on local instance and execute 4-part SELECT + local/remote JOIN
    let mut l_cli = tds_connect(local_addr, "LocalPass!2026", "master").await;
    let l_setup = exec_tds(
        &mut l_cli,
        &format!(
            "CREATE DATABASE LocalDb; GO USE LocalDb;
             CREATE TABLE dbo.Orders (OrderId INT PRIMARY KEY, ProductId INT NOT NULL, Qty INT NOT NULL);
             INSERT INTO dbo.Orders VALUES (1, 10, 3), (2, 20, 2);
             EXEC sp_addlinkedserver @server = N'REMOTESRV', @srvproduct = N'', @provider = N'SQLNCLI', @datasrc = N'{remote_addr}', @catalog = N'RemoteDb';
             EXEC sp_addlinkedsrvlogin @rmtsrvname = N'REMOTESRV', @useself = N'false', @rmtuser = N'sa', @rmtpassword = N'RemotePass!2026';"
        ),
    )
    .await;
    assert!(extract_errors(&l_setup).is_empty(), "{:?}", extract_errors(&l_setup));

    let sys_srvs = exec_tds(&mut l_cli, "SELECT name, is_linked FROM sys.servers ORDER BY server_id;").await;
    assert!(extract_errors(&sys_srvs).is_empty(), "{:?}", extract_errors(&sys_srvs));
    let rem_utf16: Vec<u8> = "REMOTESRV".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    assert!(
        sys_srvs.windows(rem_utf16.len()).any(|w| w == rem_utf16.as_slice()),
        "expected REMOTESRV in sys.servers"
    );

    let four_part = exec_tds(
        &mut l_cli,
        "SELECT Id, Title, Price FROM [REMOTESRV].[RemoteDb].[dbo].[Products] WHERE Price >= 250 ORDER BY Id;",
    )
    .await;
    assert!(extract_errors(&four_part).is_empty(), "{:?}", extract_errors(&four_part));
    assert!(four_part.windows(4).any(|w| w == 250_i32.to_le_bytes()));
    assert!(four_part.windows(4).any(|w| w == 500_i32.to_le_bytes()));

    let joined = exec_tds(
        &mut l_cli,
        "SELECT o.OrderId, o.Qty * p.Price AS Total
         FROM dbo.Orders o
         JOIN [REMOTESRV].[RemoteDb].[dbo].[Products] p ON o.ProductId = p.Id
         ORDER BY o.OrderId;",
    )
    .await;
    assert!(extract_errors(&joined).is_empty(), "{:?}", extract_errors(&joined));
    assert!(joined.windows(4).any(|w| w == 750_i32.to_le_bytes()));
    assert!(joined.windows(4).any(|w| w == 1000_i32.to_le_bytes()));

    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let _ = r_tx.send(true);
        let _ = l_tx.send(true);
        let _ = r_handle.await;
        let _ = l_handle.await;
    })
    .await;
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn backup_never_replaces_a_live_database_or_its_archive() {
    let dir = std::env::temp_dir().join(format!("pql_reserved_backup_{}", std::process::id()));
    let inst = Instance::open_dir(&dir).unwrap();
    inst.set_file_io_policy(FileIoPolicy {
        allow_file_io: true,
        backup_dir: Some(dir.clone()),
        bulk_dir: None,
    });
    inst.set_wal_archive_dir(Some(dir.clone())).unwrap();
    inst.wal_archiver().append("master", "SELECT 1").unwrap();
    for name in ["master.db", "master.db-wal", "master.db-shm", "wal_archive.jsonl", "wal_archive.pending", "wal_archive.lock"] {
        assert!(inst.backup_database("master", name).is_err(), "{name}");
        assert!(inst.backup_log("master", name).is_err(), "{name}");
    }
    assert_eq!(inst.backup_log("master", "ok.trn").unwrap(), 1);
    drop(inst);
    std::fs::remove_dir_all(dir).unwrap();
}
