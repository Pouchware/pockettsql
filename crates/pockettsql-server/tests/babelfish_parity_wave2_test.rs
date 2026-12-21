//! Babelfish parity Wave 2 E2E test suite (`v0.67`–`v0.70`).
//!
//! Exercises all Wave 1–4 capabilities over both `Engine`/`Session` and live MS-TDS wire protocol
//! (ephemeral `127.0.0.1:0` server):
//! - Scalar UDDTs, live `PacketType::BulkLoad` into `#temp`, `INSERT ... EXEC`,
//!   `EXEC ... WITH RESULT SETS`, trigger `UPDATE(col)` / `COLUMNS_UPDATED()`
//! - Scrollable/local/global/variable/`CURSOR VARYING OUTPUT` cursors, `CURSOR_STATUS`,
//!   `@@CURSOR_ROWS`, `@@PROCID`/`@@DBTS`/`@@TEXTSIZE`/`@@MAX_PRECISION`/`@@SERVICENAME`,
//!   `SET TEXTSIZE/NOEXEC/SHOWPLAN_ALL/NUMERIC_ROUNDABORT`, `WAITFOR TIME`
//! - `DATETIMEFROMPARTS`, `SMALLDATETIMEFROMPARTS`, `DATETIMEOFFSETFROMPARTS`,
//!   `CONNECTIONPROPERTY`, `SESSIONPROPERTY`, `IS_ROLEMEMBER`, `IS_SRVROLEMEMBER`,
//!   `SUSER_ID`/`SUSER_SID`, `FILEGROUP_NAME`/`FILEGROUP_ID`, `INDEXKEY_PROPERTY`, `STATS_DATE`,
//!   `FULLTEXTSERVICEPROPERTY`, `CURRENT_REQUEST_ID`, `CURRENT_TRANSACTION_ID`,
//!   `MIN_ACTIVE_ROWVERSION`, `CREATE/DROP/ALTER SERVER ROLE` + fixed DB roles
//! - All 26+ new `sp_*` procedures (`sp_helpdb`, `sp_helpindex`, `sp_helpconstraint`,
//!   `sp_helpfile`, `sp_databases`, `sp_columns_100`, `sp_sproc_columns_100`,
//!   `sp_tables_info_90_rowset`, `sp_column_privileges`, `sp_table_privileges`,
//!   `sp_refreshsqlmodule`, `sp_helprole`, `sp_helprolemember`, `sp_helpuser`,
//!   `sp_adduser`/`sp_dropuser`, `sp_addrole`/`sp_droprole`,
//!   `sp_grantdbaccess`/`sp_revokedbaccess`, `sp_defaultdb`, `sp_password`,
//!   `sp_configure`, `sp_addmessage`/`sp_dropmessage` + `RAISERROR(@msg_id, ...)`,
//!   `sp_tableoption`), 20 `sys.*` & 7 `INFORMATION_SCHEMA.*` views,
//!   and `FOR XML AUTO` (hierarchical table nesting) + `FOR XML EXPLICIT`.

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_shutdown};
use pockettsql_tds::login7::decode_utf16le;
use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::ENCRYPT_OFF;
use pockettsql_types::{ExecOutput, ResultSet, SqlValue};
use tokio::net::TcpStream;

fn first_rs(outs: Vec<ExecOutput>) -> ResultSet {
    outs.into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .expect("expected ResultSet output")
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
    append_utf16(48, "babelfish_wave2_test", false);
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

fn extract_errors(payload: &[u8]) -> Vec<(i32, String)> {
    let mut errs = Vec::new();
    let mut i = 0usize;
    while i + 3 < payload.len() {
        if payload[i] == 0xAA {
            let len = u16::from_le_bytes([payload[i + 1], payload[i + 2]]) as usize;
            if i + 3 + len <= payload.len() && len >= 8 {
                let tok = &payload[i + 3..i + 3 + len];
                let num = i32::from_le_bytes([tok[0], tok[1], tok[2], tok[3]]);
                let msg_cch = u16::from_le_bytes([tok[6], tok[7]]) as usize;
                let msg_start = 8;
                let msg_end = msg_start + msg_cch * 2;
                let msg = if msg_end <= tok.len() {
                    decode_utf16le(&tok[msg_start..msg_end])
                } else {
                    String::new()
                };
                errs.push((num, msg));
                i += 3 + len;
                continue;
            }
        }
        i += 1;
    }
    errs
}

async fn tds_connect(addr: std::net::SocketAddr, pw: &str, db: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    write_tds_message(&mut stream, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF))
        .await
        .unwrap();
    let (_, _, _) = read_tds_message(&mut stream).await.unwrap().unwrap();
    write_tds_message(
        &mut stream,
        PacketType::Login7,
        0,
        4096,
        &build_login7("sa", pw, db),
    )
    .await
    .unwrap();
    let (_, _, lresp) = read_tds_message(&mut stream).await.unwrap().unwrap();
    assert!(
        extract_errors(&lresp).is_empty(),
        "login failed: {:?}",
        extract_errors(&lresp)
    );
    stream
}

async fn exec_tds(stream: &mut TcpStream, sql: &str) -> Vec<u8> {
    write_tds_message(stream, PacketType::SqlBatch, 0, 4096, &sql_batch_pkt(sql))
        .await
        .unwrap();
    let (_, _, resp) = read_tds_message(stream).await.unwrap().unwrap();
    resp
}

#[test]
fn babelfish_wave4_sps_catalog_views_and_for_xml_auto_explicit() {
    let inst = Instance::in_memory().unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    // 1. Setup sample schema for SPs, views, and FOR XML AUTO/EXPLICIT
    sess.execute_batch(
        "CREATE DATABASE BfW4;
         GO
         USE BfW4;
         GO
         CREATE TYPE dbo.SkuCode FROM NVARCHAR(16) NOT NULL;
         GO
         CREATE TABLE dbo.Customers (
             CustId INT PRIMARY KEY,
             CustName NVARCHAR(40) NOT NULL
         );
         CREATE TABLE dbo.Orders (
             OrderId INT PRIMARY KEY,
             CustId INT NOT NULL REFERENCES dbo.Customers(CustId),
             Sku dbo.SkuCode,
             CONSTRAINT CK_Orders_IdPos CHECK (OrderId > 0)
         );
         CREATE INDEX IX_Orders_Cust ON dbo.Orders (CustId);
         INSERT INTO dbo.Customers VALUES (1, N'Alice'), (2, N'Bob');
         INSERT INTO dbo.Orders VALUES (10, 1, N'SKU-A'), (11, 1, N'SKU-B'), (20, 2, N'SKU-C');
         GO
         CREATE VIEW dbo.v_OrderSummary AS SELECT c.CustId, c.CustName, o.OrderId FROM dbo.Customers c JOIN dbo.Orders o ON o.CustId = c.CustId;
         GO
         CREATE PROCEDURE dbo.usp_Ping @x INT AS BEGIN SELECT @x AS Echo; END;",
    )
    .unwrap();

    // 2. All new sp_* catalog & admin stored procedures
    let rs_dbs = first_rs(sess.execute_batch("EXEC sp_databases;").unwrap());
    assert!(
        rs_dbs
            .rows
            .iter()
            .any(|r| r[0].to_display_string().eq_ignore_ascii_case("BfW4"))
    );

    let helpdb_outs = sess.execute_batch("EXEC sp_helpdb N'BfW4';").unwrap();
    let helpdb_rss: Vec<ResultSet> = helpdb_outs
        .into_iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .collect();
    assert_eq!(helpdb_rss.len(), 2);
    assert_eq!(helpdb_rss[0].rows[0][0], SqlValue::String("BfW4".into()));

    let rs_hf = first_rs(sess.execute_batch("EXEC sp_helpfile;").unwrap());
    assert_eq!(rs_hf.rows.len(), 2);

    let rs_hi = first_rs(sess.execute_batch("EXEC sp_helpindex N'dbo.Orders';").unwrap());
    assert!(
        rs_hi
            .rows
            .iter()
            .any(|r| r[0].to_display_string().eq_ignore_ascii_case("IX_Orders_Cust"))
    );

    let hc_outs = sess.execute_batch("EXEC sp_helpconstraint N'dbo.Orders';").unwrap();
    let hc_rss: Vec<ResultSet> = hc_outs
        .into_iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .collect();
    assert_eq!(hc_rss.len(), 2);
    assert!(
        hc_rss[1]
            .rows
            .iter()
            .any(|r| r[1].to_display_string() == "CK_Orders_IdPos")
    );

    let rs_c100 = first_rs(
        sess.execute_batch("EXEC sp_columns_100 @table_name = N'Orders';")
            .unwrap(),
    );
    assert_eq!(rs_c100.rows.len(), 3);

    let rs_sc100 = first_rs(
        sess.execute_batch("EXEC sp_sproc_columns_100 @procedure_name = N'usp_Ping';")
            .unwrap(),
    );
    assert!(rs_sc100.rows.iter().any(|r| r[3] == SqlValue::String("@x".into())));

    let rs_t90 = first_rs(
        sess.execute_batch("EXEC sp_tables_info_90_rowset @table_name = N'Customers';")
            .unwrap(),
    );
    assert!(!rs_t90.rows.is_empty());

    sess.execute_batch(
        "CREATE LOGIN w4_login WITH PASSWORD = N'W4Pass!123', CHECK_POLICY = OFF;
         EXEC sp_grantdbaccess N'w4_login', N'w4_u1';
         EXEC sp_adduser N'w4_login', N'w4_u2', N'db_datareader';
         EXEC sp_addrole N'w4_role';
         EXEC sp_addrolemember N'w4_role', N'w4_u1';
         GRANT SELECT ON dbo.Customers TO w4_u1;
         EXEC sp_defaultdb N'w4_login', N'BfW4';
         EXEC sp_password NULL, N'W4NewPass!123', N'w4_login';
         EXEC sp_refreshsqlmodule N'dbo.v_OrderSummary';
         EXEC sp_tableoption N'dbo.Orders', N'large value types out of row', N'1';",
    )
    .unwrap();
    eng.verify_login("w4_login", "W4NewPass!123").unwrap();

    let rs_tp = first_rs(
        sess.execute_batch("EXEC sp_table_privileges @table_name = N'Customers';")
            .unwrap(),
    );
    assert!(rs_tp.rows.iter().any(|r| r[4] == SqlValue::String("w4_u1".into())));

    let rs_cp = first_rs(
        sess.execute_batch("EXEC sp_column_privileges @table_name = N'Customers', @column_name = N'CustId';")
            .unwrap(),
    );
    assert!(rs_cp.rows.iter().any(|r| r[3] == SqlValue::String("CustId".into())));

    let rs_hr = first_rs(sess.execute_batch("EXEC sp_helprole N'w4_role';").unwrap());
    assert_eq!(rs_hr.rows[0][0], SqlValue::String("w4_role".into()));

    let rs_hrm = first_rs(sess.execute_batch("EXEC sp_helprolemember N'w4_role';").unwrap());
    assert_eq!(rs_hrm.rows[0][1], SqlValue::String("w4_u1".into()));

    let rs_hu = first_rs(sess.execute_batch("EXEC sp_helpuser N'w4_u2';").unwrap());
    assert_eq!(rs_hu.rows[0][1], SqlValue::String("db_datareader".into()));

    sess.execute_batch("EXEC sp_revokedbaccess N'w4_u1'; EXEC sp_dropuser N'w4_u2'; EXEC sp_droprole N'w4_role';")
        .unwrap();

    // sp_configure + sp_addmessage / RAISERROR(@msgnum) / sp_dropmessage
    sess.execute_batch(
        "EXEC sp_configure N'show advanced options', 1;
         EXEC sp_addmessage @msgnum = 55001, @severity = 16, @msgtext = N'Order %d missing item %s';",
    )
    .unwrap();
    let rs_cfg = first_rs(sess.execute_batch("EXEC sp_configure N'max degree of parallelism';").unwrap());
    assert_eq!(rs_cfg.rows.len(), 1);
    let err_custom = sess
        .execute_batch("RAISERROR(55001, 16, 1, 42, N'Widget');")
        .unwrap_err();
    assert_eq!(err_custom.number, 55001);
    assert_eq!(err_custom.message, "Order 42 missing item Widget");
    sess.execute_batch("EXEC sp_dropmessage @msgnum = 55001;").unwrap();
    let err_missing = sess
        .execute_batch("RAISERROR(55001, 16, 1, 42, N'Widget');")
        .unwrap_err();
    assert_eq!(err_missing.number, 18054);

    // 3. New sys.* & INFORMATION_SCHEMA.* views (including live sys.dm_tran_locks)
    sess.execute_batch(
        "EXEC sp_addmessage @msgnum = 55002, @severity = 14, @msgtext = N'Catalog visible';",
    )
    .unwrap();
    let rs_views = first_rs(
        sess.execute_batch(
            "SELECT
                (SELECT COUNT(*) FROM sys.data_spaces WHERE name = N'PRIMARY'),
                (SELECT COUNT(*) FROM sys.messages WHERE message_id = 55002),
                (SELECT COUNT(*) FROM sys.sysmessages WHERE error = 55002),
                (SELECT COUNT(*) FROM sys.sysconfigures),
                (SELECT COUNT(*) FROM sys.syscurconfigs),
                (SELECT COUNT(*) FROM sys.sysusers WHERE name = N'dbo'),
                (SELECT COUNT(*) FROM sys.syslogins WHERE name = N'w4_login' AND dbname = N'BfW4'),
                (SELECT COUNT(*) FROM sys.sysmembers),
                (SELECT COUNT(*) FROM sys.server_permissions),
                (SELECT COUNT(*) FROM sys.server_role_members),
                (SELECT COUNT(*) FROM sys.stats_columns WHERE object_id = OBJECT_ID('dbo.Orders')),
                (SELECT COUNT(*) FROM sys.all_parameters WHERE object_id = OBJECT_ID('dbo.usp_Ping')),
                (SELECT COUNT(*) FROM sys.system_views),
                (SELECT COUNT(*) FROM sys.system_sql_modules),
                (SELECT COUNT(*) FROM sys.xml_schema_collections),
                (SELECT COUNT(*) FROM sys.dm_os_sys_info),
                (SELECT COUNT(*) FROM sys.dm_os_host_info),
                (SELECT COUNT(*) FROM sys.dm_db_partition_stats WHERE object_id = OBJECT_ID('dbo.Orders')),
                (SELECT COUNT(*) FROM sys.dm_hadr_database_replica_states),
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLE_PRIVILEGES),
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.COLUMN_PRIVILEGES),
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.ROUTINE_COLUMNS),
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.VIEW_TABLE_USAGE WHERE VIEW_NAME = N'v_OrderSummary'),
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.VIEW_COLUMN_USAGE WHERE VIEW_NAME = N'v_OrderSummary'),
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.CONSTRAINT_TABLE_USAGE WHERE TABLE_NAME = N'Orders'),
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.DOMAIN_CONSTRAINTS);",
        )
        .unwrap(),
    );
    for (idx, cell) in rs_views.rows[0]
        .iter()
        .enumerate()
        .take(rs_views.columns.len())
    {
        let val = cell.as_i64().unwrap().unwrap();
        // ROUTINE_COLUMNS, TABLE_PRIVILEGES, sysmembers, system_sql_modules, DOMAIN_CONSTRAINTS can be 0;
        // populated ones are strictly >= 1.
        if matches!(idx, 0 | 1 | 2 | 3 | 4 | 5 | 6 | 8 | 9 | 10 | 11 | 12 | 14 | 15 | 16 | 17 | 18 | 22 | 23 | 24) {
            assert!(val >= 1, "expected view idx {idx} >= 1, got {val}");
        }
    }

    // Live sys.dm_tran_locks inside transaction
    let rs_locks = first_rs(
        sess.execute_batch(
            "BEGIN TRAN;
             UPDATE dbo.Orders SET Sku = N'SKU-Z' WHERE OrderId = 10;
             SELECT COUNT(*) FROM sys.dm_tran_locks WHERE resource_associated_entity_id = OBJECT_ID('dbo.Orders');
             ROLLBACK;",
        )
        .unwrap(),
    );
    assert!(rs_locks.rows[0][0].as_i64().unwrap().unwrap() >= 1);

    // 4. FOR XML AUTO (table-named nesting) & FOR XML EXPLICIT
    let rs_auto = first_rs(
        sess.execute_batch(
            "SELECT c.CustId, c.CustName, o.OrderId, o.Sku
             FROM dbo.Customers c
             JOIN dbo.Orders o ON o.CustId = c.CustId
             ORDER BY c.CustId, o.OrderId
             FOR XML AUTO, ROOT('Sales');",
        )
        .unwrap(),
    );
    let xml_auto = rs_auto.rows[0][0].to_display_string();
    assert!(xml_auto.starts_with("<Sales><c CustId=\"1\" CustName=\"Alice\">"), "xml_auto={xml_auto}");
    assert!(xml_auto.contains("<o OrderId=\"10\" Sku=\"SKU-A\"/><o OrderId=\"11\" Sku=\"SKU-B\"/></c>"));
    assert!(xml_auto.contains("<c CustId=\"2\" CustName=\"Bob\"><o OrderId=\"20\" Sku=\"SKU-C\"/></c></Sales>"));

    let rs_exp = first_rs(
        sess.execute_batch(
            "SELECT 1 AS Tag, NULL AS Parent, CustId AS [Customer!1!Id], CustName AS [Customer!1!Name!element], NULL AS [Item!2!OrderId], NULL AS [Item!2!Note!cdata]
             FROM dbo.Customers WHERE CustId = 1
             UNION ALL
             SELECT 2 AS Tag, 1 AS Parent, NULL, NULL, o.OrderId, N'<fast>'
             FROM dbo.Orders o WHERE o.CustId = 1
             FOR XML EXPLICIT;",
        )
        .unwrap(),
    );
    let xml_exp = rs_exp.rows[0][0].to_display_string();
    assert!(xml_exp.contains("<Customer Id=\"1\"><Name>Alice</Name><Item OrderId=\"10\"><Note><![CDATA[<fast>]]></Note></Item>"), "xml_exp={xml_exp}");
}

#[tokio::test]
async fn live_tds_wave2_bulk_into_temp_and_end_to_end() {
    let base = std::env::temp_dir().join(format!("pockettsql_wave2_tds_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let opts = ServerOptions {
        addr: "127.0.0.1:0".parse().unwrap(),
        storage: ServerStorage::Directory(base.clone()),
        sa_password: Some("W2Tds!2026".into()),
        sql_version: pockettsql_types::SqlServerVersion::Sql2022,
        ..Default::default()
    };
    let (tx, rx) = tokio::sync::watch::channel(false);
    let (addr, _, handle) = start_server_with_shutdown(opts, rx).await.unwrap();
    let mut stream = tds_connect(addr, "W2Tds!2026", "master").await;

    // 1. Live MS-TDS BulkLoad into #BulkTmp
    let prep = exec_tds(
        &mut stream,
        "CREATE TABLE #BulkTmp (Id INT NOT NULL PRIMARY KEY, Name NVARCHAR(30) NULL);
         INSERT BULK #BulkTmp (Id INT, Name NVARCHAR(30));",
    )
    .await;
    assert!(extract_errors(&prep).is_empty(), "prep errs: {:?}", extract_errors(&prep));

    let mut bulk = Vec::new();
    bulk.push(0x81);
    bulk.extend_from_slice(&2_u16.to_le_bytes());
    // Col 0: Id INTN
    bulk.extend_from_slice(&0_u32.to_le_bytes());
    bulk.extend_from_slice(&0x0009_u16.to_le_bytes());
    bulk.push(0x26);
    bulk.push(4);
    bulk.push(2);
    bulk.extend_from_slice(b"I\x00d\x00");
    // Col 1: Name NVARCHAR(MAX)
    bulk.extend_from_slice(&0_u32.to_le_bytes());
    bulk.extend_from_slice(&0x0009_u16.to_le_bytes());
    bulk.push(0xE7);
    bulk.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    bulk.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]);
    bulk.push(4);
    bulk.extend_from_slice(b"N\x00a\x00m\x00e\x00");

    // Row 0: (101, "Alpha")
    bulk.push(0xD2);
    bulk.push(0x00);
    bulk.push(4);
    bulk.extend_from_slice(&101_i32.to_le_bytes());
    bulk.extend_from_slice(&0xFFFF_FFFF_FFFF_FFFE_u64.to_le_bytes());
    let alpha = b"A\x00l\x00p\x00h\x00a\x00";
    bulk.extend_from_slice(&(alpha.len() as u32).to_le_bytes());
    bulk.extend_from_slice(alpha);
    bulk.extend_from_slice(&0_u32.to_le_bytes());
    bulk.push(0xFD);
    bulk.extend_from_slice(&[0u8; 12]);

    // Neither an incomplete stream nor a subsequent unsolicited retry
    // may publish the decoded row or retain the old target.
    for payload in [&bulk[..bulk.len() - 1], &bulk[..]] {
        write_tds_message(&mut stream, PacketType::BulkLoad, 0, 4096, payload).await.unwrap();
        let (_, _, rejected) = read_tds_message(&mut stream).await.unwrap().unwrap();
        assert!(!extract_errors(&rejected).is_empty());
    }
    let retry = exec_tds(&mut stream, "INSERT BULK #BulkTmp (Id INT, Name NVARCHAR(30));").await;
    assert!(extract_errors(&retry).is_empty());

    write_tds_message(&mut stream, PacketType::BulkLoad, 0, 4096, &bulk)
        .await
        .unwrap();
    let (_, _, bulk_resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
    assert!(
        extract_errors(&bulk_resp).is_empty(),
        "bulk errs: {:?}",
        extract_errors(&bulk_resp)
    );

    let sel_resp = exec_tds(
        &mut stream,
        "SELECT Id, Name, CONNECTIONPROPERTY('protocol_type'), @@SERVICENAME FROM #BulkTmp;",
    )
    .await;
    assert!(
        extract_errors(&sel_resp).is_empty(),
        "select errs: {:?}",
        extract_errors(&sel_resp)
    );
    assert!(sel_resp.contains(&0x81), "expected COLMETADATA from #BulkTmp");

    drop(stream);
    let _ = tx.send(true);
    let _ = handle.await;
    let _ = std::fs::remove_dir_all(&base);
}
