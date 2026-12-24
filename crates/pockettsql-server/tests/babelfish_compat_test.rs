//! Babelfish-informed SQL Server T-SQL and MS-TDS compatibility suite (`v0.65`).
//!
//! Covers 90+ scenarios across SET session semantics, `@table` rollback survival,
//! Babelfish built-in functions, ODBC/JDBC catalog SPs, full API cursor RPCs,
//! `sp_reset_connection`, `NOCHECK`/`WITH CHECK CHECK` constraints, `OPENQUERY`,
//! partitioning, fixed DB roles + ownership chaining + DDL cache invalidation,
//! and core T-SQL features over both `Engine` and live MS-TDS wire protocol.

use std::sync::Arc;

use pockettsql_catalog::{Instance, LinkedServerClient, LinkedServerConfig};
use pockettsql_engine::{Engine, RpcCall, RpcParam, Session};
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_shutdown};
use pockettsql_tds::login7::decode_utf16le;
use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::ENCRYPT_OFF;
use pockettsql_types::{ColumnMeta, ExecOutput, ResultSet, SqlError, SqlType, SqlValue};
use tokio::net::TcpStream;

fn open_session(db_name: &str) -> (Arc<Engine>, Session) {
    let inst = Instance::in_memory().unwrap();
    let eng = Engine::new(inst);
    let mut master = eng.open_session("master", "sa").unwrap();
    master
        .execute_batch(&format!("CREATE DATABASE [{db_name}];"))
        .unwrap();
    let sess = eng.open_session(db_name, "sa").unwrap();
    (eng, sess)
}

fn first_rs(outputs: Vec<ExecOutput>) -> ResultSet {
    outputs
        .into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .expect("expected ResultSet output")
}

fn scalar_val(sess: &mut Session, sql: &str) -> SqlValue {
    let rs = first_rs(sess.execute_batch(sql).unwrap());
    rs.rows[0][0].clone()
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
    append_utf16(48, "babelfish_compat_test", false);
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

fn push_utf16le(buf: &mut Vec<u8>, s: &str) {
    for u in s.encode_utf16() {
        buf.extend_from_slice(&u.to_le_bytes());
    }
}

fn push_rpc_param_header(buf: &mut Vec<u8>, name: &str, status: u8) {
    let cch = name.encode_utf16().count() as u8;
    buf.push(cch);
    push_utf16le(buf, name);
    buf.push(status);
}

fn push_rpc_int(buf: &mut Vec<u8>, name: &str, val: Option<i32>, is_output: bool) {
    push_rpc_param_header(buf, name, u8::from(is_output));
    buf.push(0x26); // INTN
    buf.push(4);
    match val {
        Some(n) => {
            buf.push(4);
            buf.extend_from_slice(&n.to_le_bytes());
        }
        None => buf.push(0),
    }
}

fn push_rpc_nvarchar(buf: &mut Vec<u8>, name: &str, val: Option<&str>, is_output: bool) {
    push_rpc_param_header(buf, name, u8::from(is_output));
    buf.push(0xE7); // NVARCHARTYPE
    buf.extend_from_slice(&8000_u16.to_le_bytes());
    buf.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]); // collation
    match val {
        Some(s) => {
            let blen = (s.encode_utf16().count() * 2) as u16;
            buf.extend_from_slice(&blen.to_le_bytes());
            push_utf16le(buf, s);
        }
        None => buf.extend_from_slice(&0xFFFF_u16.to_le_bytes()),
    }
}

fn build_rpc_pkt_named(proc_name: &str, params_bytes: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&4_u32.to_le_bytes()); // ALL_HEADERS empty
    let cch = proc_name.encode_utf16().count() as u16;
    payload.extend_from_slice(&cch.to_le_bytes());
    push_utf16le(&mut payload, proc_name);
    payload.extend_from_slice(&0_u16.to_le_bytes()); // OptionFlags
    payload.extend_from_slice(params_bytes);
    payload
}

fn build_rpc_pkt_procid(proc_id: u16, params_bytes: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&4_u32.to_le_bytes()); // ALL_HEADERS empty
    payload.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    payload.extend_from_slice(&proc_id.to_le_bytes());
    payload.extend_from_slice(&0_u16.to_le_bytes()); // OptionFlags
    payload.extend_from_slice(params_bytes);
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

fn extract_first_return_i32(payload: &[u8], param_name: &str) -> Option<i32> {
    // Scan for RETURNVALUE token (0xAC) carrying a 4-byte INTN value.
    for i in 0..payload.len() {
        if payload[i] == 0xAC && i + 4 < payload.len() {
            let name_cch = payload[i + 3] as usize;
            let name_start = i + 4;
            let name_end = name_start + name_cch * 2;
            if name_end + 8 <= payload.len() {
                let name = decode_utf16le(&payload[name_start..name_end]);
                if name.eq_ignore_ascii_case(param_name) {
                    // Status(1) + UserType(4) + Flags(2) = 7 bytes before TYPE_INFO
                    let ti_start = name_end + 7;
                    if ti_start + 7 <= payload.len() && payload[ti_start] == 0x26 {
                        let val_len = payload[ti_start + 2];
                        if val_len == 4 && ti_start + 7 <= payload.len() {
                            return Some(i32::from_le_bytes([
                                payload[ti_start + 3],
                                payload[ti_start + 4],
                                payload[ti_start + 5],
                                payload[ti_start + 6],
                            ]));
                        }
                    }
                }
            }
        }
    }
    None
}

// ============================================================================
// Group 1 (Scenarios 1..20): SET Session Options, @@OPTIONS, Built-in Session Vars
// ============================================================================
#[test]
fn babelfish_set_options_and_session_semantics() {
    let (_eng, mut sess) = open_session("BfSetOpts");
    sess.execute_batch(
        "CREATE TABLE dbo.Nums (Id INT PRIMARY KEY, Name NVARCHAR(40));
         INSERT INTO dbo.Nums VALUES (1, N'one'), (2, N'two'), (3, N'three'), (4, N'four');",
    )
    .unwrap();

    // 1. Default @@OPTIONS bitmask & @@DATEFIRST & @@LOCK_TIMEOUT & @@MICROSOFTVERSION
    let rs0 = first_rs(
        sess.execute_batch(
            "SELECT @@OPTIONS, @@DATEFIRST, @@LOCK_TIMEOUT, @@MICROSOFTVERSION;",
        )
        .unwrap(),
    );
    assert_eq!(rs0.rows[0][0], SqlValue::Int(5432));
    assert_eq!(rs0.rows[0][1], SqlValue::TinyInt(7));
    assert_eq!(rs0.rows[0][2], SqlValue::Int(-1));
    assert!(matches!(rs0.rows[0][3], SqlValue::Int(v) if v > 0));

    // 2..4. SET IMPLICIT_TRANSACTIONS ON auto-begins on INSERT, reverts on ROLLBACK, persists on COMMIT
    sess.execute_batch(
        "SET IMPLICIT_TRANSACTIONS ON;
         INSERT INTO dbo.Nums VALUES (10, N'implicit_rb');",
    )
    .unwrap();
    assert_eq!(scalar_val(&mut sess, "SELECT @@TRANCOUNT;"), SqlValue::Int(1));
    sess.execute_batch("ROLLBACK TRAN;").unwrap();
    assert_eq!(scalar_val(&mut sess, "SELECT @@TRANCOUNT;"), SqlValue::Int(0));
    assert_eq!(
        scalar_val(&mut sess, "SELECT COUNT(*) FROM dbo.Nums WHERE Id = 10;"),
        SqlValue::Int(0)
    );
    sess.execute_batch(
        "INSERT INTO dbo.Nums VALUES (11, N'implicit_ok');
         COMMIT TRAN;
         SET IMPLICIT_TRANSACTIONS OFF;",
    )
    .unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT COUNT(*) FROM dbo.Nums WHERE Id = 11;"),
        SqlValue::Int(1)
    );

    // 5..7. SET ROWCOUNT N caps SELECT, UPDATE, DELETE, then SET ROWCOUNT 0 lifts limit
    sess.execute_batch("SET ROWCOUNT 2;").unwrap();
    let rs_rc = first_rs(sess.execute_batch("SELECT Id FROM dbo.Nums ORDER BY Id;").unwrap());
    assert_eq!(rs_rc.rows.len(), 2);
    assert_eq!(
        scalar_val(&mut sess, "SELECT ROWCOUNT_BIG();"),
        SqlValue::BigInt(2)
    );
    sess.execute_batch("UPDATE dbo.Nums SET Name = N'capped'; SET ROWCOUNT 0;")
        .unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT COUNT(*) FROM dbo.Nums WHERE Name = N'capped';"),
        SqlValue::Int(2)
    );
    let rs_full = first_rs(sess.execute_batch("SELECT Id FROM dbo.Nums;").unwrap());
    assert_eq!(rs_full.rows.len(), 5);

    // 8..9. SET DATEFIRST changes @@DATEFIRST and DATEPART(weekday, ...)
    // 2026-06-08 is Monday -> weekday=1 when DATEFIRST=1, weekday=2 when DATEFIRST=7
    sess.execute_batch("SET DATEFIRST 1;").unwrap();
    assert_eq!(scalar_val(&mut sess, "SELECT @@DATEFIRST;"), SqlValue::TinyInt(1));
    assert_eq!(
        scalar_val(&mut sess, "SELECT DATEPART(weekday, '2026-06-08');"),
        SqlValue::Int(1)
    );
    sess.execute_batch("SET DATEFIRST 7;").unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT DATEPART(weekday, '2026-06-08');"),
        SqlValue::Int(2)
    );

    // 10..11. SET DATEFORMAT dmy vs mdy
    sess.execute_batch("SET DATEFORMAT dmy;").unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT MONTH(CAST('15/06/2026' AS DATE));"),
        SqlValue::Int(6)
    );
    sess.execute_batch("SET DATEFORMAT mdy;").unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT DAY(CAST('06/15/2026' AS DATE));"),
        SqlValue::Int(15)
    );

    // 12..13. SET ANSI_NULLS OFF vs ON
    sess.execute_batch("SET ANSI_NULLS OFF;").unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT CASE WHEN NULL = NULL THEN 1 ELSE 0 END;"),
        SqlValue::Int(1)
    );
    assert_eq!(
        scalar_val(&mut sess, "SELECT CASE WHEN 5 <> NULL THEN 1 ELSE 0 END;"),
        SqlValue::Int(1)
    );
    sess.execute_batch("SET ANSI_NULLS ON;").unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT CASE WHEN NULL = NULL THEN 1 ELSE 0 END;"),
        SqlValue::Int(0)
    );

    // 14..15. SET CONCAT_NULL_YIELDS_NULL OFF vs ON
    sess.execute_batch("SET CONCAT_NULL_YIELDS_NULL OFF;").unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT 'bf_' + NULL;"),
        SqlValue::String("bf_".into())
    );
    sess.execute_batch("SET CONCAT_NULL_YIELDS_NULL ON;").unwrap();
    assert_eq!(scalar_val(&mut sess, "SELECT 'bf_' + NULL;"), SqlValue::Null);

    // 16. SET QUOTED_IDENTIFIER OFF allows double-quoted string literals
    sess.execute_batch("SET QUOTED_IDENTIFIER OFF;").unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT \"literal_dq\";"),
        SqlValue::String("literal_dq".into())
    );
    sess.execute_batch("SET QUOTED_IDENTIFIER ON;").unwrap();

    // 17..18. ARITHIGNORE cannot override ANSI_WARNINGS or ARITHABORT.
    assert_eq!(sess.execute_batch("SELECT 10 / 0;").unwrap_err().number, 8134);
    sess.execute_batch("SET ARITHABORT OFF; SET ANSI_WARNINGS OFF;")
        .unwrap();
    assert_eq!(scalar_val(&mut sess, "SELECT 10 / 0;"), SqlValue::Null);
    sess.execute_batch("SET ARITHABORT ON; SET ANSI_WARNINGS ON; SET ARITHIGNORE ON;")
        .unwrap();
    let err = sess.execute_batch("SELECT 10 / 0;").unwrap_err();
    assert_eq!((err.number, err.severity, err.state), (8134, 16, 1));
    sess.execute_batch("SET ARITHIGNORE OFF;").unwrap();

    // 19. SET PARSEONLY ON parses without executing DML, still validates syntax
    sess.execute_batch("SET PARSEONLY ON;").unwrap();
    sess.execute_batch("INSERT INTO dbo.Nums VALUES (999, N'ghost');")
        .unwrap();
    assert!(sess.execute_batch("SELECT FROM WHERE;").is_err());
    sess.execute_batch("SET PARSEONLY OFF;").unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT COUNT(*) FROM dbo.Nums WHERE Id = 999;"),
        SqlValue::Int(0)
    );

    // 20. SET CONTEXT_INFO + CONTEXT_INFO() + SET ANSI_DEFAULTS + @@OPTIONS bits
    sess.execute_batch("SET CONTEXT_INFO 0xDEADBEEF; SET ANSI_DEFAULTS ON;")
        .unwrap();
    let ctx = scalar_val(&mut sess, "SELECT CONTEXT_INFO();");
    match ctx {
        SqlValue::Binary(b) => {
            assert_eq!(&b[..4], &[0xDE, 0xAD, 0xBE, 0xEF]);
            assert_eq!(&b[4..], &[0; 124]);
        }
        other => panic!("expected 128-byte binary CONTEXT_INFO, got {other:?}"),
    }
    let opts_on = scalar_val(&mut sess, "SELECT @@OPTIONS;");
    assert!(matches!(opts_on, SqlValue::Int(m) if (m & 2) != 0 && (m & 8) != 0 && (m & 16) != 0));
    sess.execute_batch("SET ANSI_DEFAULTS OFF;").unwrap();
}

// ============================================================================
// Group 2 (Scenarios 21..26): @table Variable Rollback Survival
// ============================================================================
#[test]
fn babelfish_table_variable_rollback_survival() {
    let (_eng, mut sess) = open_session("BfTableVar");
    sess.execute_batch("CREATE TABLE dbo.Perm (Id INT PRIMARY KEY, Note NVARCHAR(30));")
        .unwrap();

    // 21..23. @t survives full ROLLBACK TRAN (INSERT, UPDATE, DELETE inside tx retained)
    let rs = first_rs(
        sess.execute_batch(
            "DECLARE @audit TABLE (Step INT, Msg NVARCHAR(40));
             INSERT INTO @audit VALUES (1, N'before'), (2, N'to_delete');
             BEGIN TRAN;
             INSERT INTO dbo.Perm VALUES (1, N'rolled_back');
             INSERT INTO @audit VALUES (3, N'during_tx');
             UPDATE @audit SET Msg = N'updated_during_tx' WHERE Step = 1;
             DELETE FROM @audit WHERE Step = 2;
             ROLLBACK TRAN;
             SELECT Step, Msg FROM @audit ORDER BY Step;",
        )
        .unwrap(),
    );
    assert_eq!(rs.rows.len(), 2);
    assert_eq!(rs.rows[0][0], SqlValue::Int(1));
    assert_eq!(rs.rows[0][1], SqlValue::String("updated_during_tx".into()));
    assert_eq!(rs.rows[1][0], SqlValue::Int(3));
    assert_eq!(rs.rows[1][1], SqlValue::String("during_tx".into()));
    assert_eq!(
        scalar_val(&mut sess, "SELECT COUNT(*) FROM dbo.Perm;"),
        SqlValue::Int(0)
    );

    // 24..25. @t survives SAVE TRAN / ROLLBACK TRAN sp1
    let rs_sp = first_rs(
        sess.execute_batch(
            "DECLARE @log TABLE (Id INT);
             BEGIN TRAN;
             INSERT INTO dbo.Perm VALUES (10, N'kept');
             SAVE TRAN sp1;
             INSERT INTO dbo.Perm VALUES (20, N'reverted');
             INSERT INTO @log VALUES (100);
             ROLLBACK TRAN sp1;
             COMMIT TRAN;
             SELECT (SELECT COUNT(*) FROM @log), (SELECT COUNT(*) FROM dbo.Perm);",
        )
        .unwrap(),
    );
    assert_eq!(rs_sp.rows[0][0], SqlValue::Int(1));
    assert_eq!(rs_sp.rows[0][1], SqlValue::Int(1));

    // 26. @t audit inside TRY/CATCH after ROLLBACK TRAN
    let rs_tc = first_rs(
        sess.execute_batch(
            "DECLARE @errLog TABLE (ErrNo INT, Detail NVARCHAR(80));
             BEGIN TRY
                 BEGIN TRAN;
                 INSERT INTO dbo.Perm VALUES (99, N'will_fail');
                 INSERT INTO @errLog VALUES (0, N'attempt');
                 DECLARE @z INT = 1 / 0;
                 COMMIT TRAN;
             END TRY
             BEGIN CATCH
                 IF @@TRANCOUNT > 0 ROLLBACK TRAN;
                 INSERT INTO @errLog VALUES (ERROR_NUMBER(), ERROR_MESSAGE());
             END CATCH
             SELECT ErrNo FROM @errLog ORDER BY ErrNo;",
        )
        .unwrap(),
    );
    assert_eq!(rs_tc.rows.len(), 2);
    assert_eq!(rs_tc.rows[0][0], SqlValue::Int(0));
    assert_eq!(rs_tc.rows[1][0], SqlValue::Int(8134));
    assert_eq!(
        scalar_val(&mut sess, "SELECT COUNT(*) FROM dbo.Perm WHERE Id = 99;"),
        SqlValue::Int(0)
    );
}

// ============================================================================
// Group 3 (Scenarios 27..48): Wave 2 Babelfish Built-in Functions
// ============================================================================
#[test]
fn babelfish_builtin_functions_parity() {
    let (_eng, mut sess) = open_session("BfBuiltins");
    sess.execute_batch(
        "CREATE TABLE dbo.IdCustom (Id INT IDENTITY(100, 5) PRIMARY KEY, V NVARCHAR(30));
         CREATE TABLE dbo.TrgA (Id INT PRIMARY KEY);
         CREATE TABLE dbo.TrgB (Id INT PRIMARY KEY);
         CREATE TABLE dbo.TrgLog (Msg NVARCHAR(80));",
    )
    .unwrap();

    // 27..29. ERROR_PROCEDURE() inside batch (NULL), inside proc, inside nested proc
    assert_eq!(
        caught_scalar(
            &mut sess,
            "BEGIN TRY SELECT 1/0; END TRY BEGIN CATCH SELECT ERROR_PROCEDURE(); END CATCH;"
        ),
        SqlValue::Null
    );
    sess.execute_batch(
        "CREATE PROCEDURE dbo.usp_InnerErr AS BEGIN
             BEGIN TRY
                 SELECT 1/0;
             END TRY
             BEGIN CATCH
                 SELECT ERROR_PROCEDURE();
             END CATCH
         END;
         GO
         CREATE PROCEDURE dbo.usp_OuterErr AS BEGIN EXEC dbo.usp_InnerErr; END;",
    )
    .unwrap();
    assert_eq!(
        caught_scalar(&mut sess, "EXEC dbo.usp_OuterErr;"),
        SqlValue::String("dbo.usp_InnerErr".into())
    );

    // 30..32. TRIGGER_NESTLEVEL() & TRIGGER_NESTLEVEL(OBJECT_ID(...)) (nested triggers)
    assert_eq!(scalar_val(&mut sess, "SELECT TRIGGER_NESTLEVEL();"), SqlValue::Int(0));
    sess.execute_batch(
        "CREATE TRIGGER dbo.trg_OnA ON dbo.TrgA AFTER INSERT AS BEGIN
             INSERT INTO dbo.TrgLog VALUES (
                 N'A:' + CAST(TRIGGER_NESTLEVEL() AS NVARCHAR(10)) + N':' +
                 CAST(TRIGGER_NESTLEVEL(OBJECT_ID('dbo.trg_OnA')) AS NVARCHAR(10))
             );
             INSERT INTO dbo.TrgB SELECT Id FROM INSERTED;
         END;
         GO
         CREATE TRIGGER dbo.trg_OnB ON dbo.TrgB AFTER INSERT AS BEGIN
             INSERT INTO dbo.TrgLog VALUES (
                 N'B:' + CAST(TRIGGER_NESTLEVEL() AS NVARCHAR(10)) + N':' +
                 CAST(TRIGGER_NESTLEVEL(OBJECT_ID('dbo.trg_OnB')) AS NVARCHAR(10)) + N':' +
                 CAST(TRIGGER_NESTLEVEL(OBJECT_ID('dbo.trg_OnA')) AS NVARCHAR(10))
             );
         END;",
    )
    .unwrap();
    sess.execute_batch("INSERT INTO dbo.TrgA VALUES (1);").unwrap();
    let rs_tl = first_rs(sess.execute_batch("SELECT Msg FROM dbo.TrgLog;").unwrap());
    let msgs: Vec<String> = rs_tl
        .rows
        .iter()
        .map(|r| r[0].to_display_string())
        .collect();
    assert!(msgs.contains(&"A:1:1".to_string()), "got {msgs:?}");
    assert!(msgs.contains(&"B:2:1:1".to_string()), "got {msgs:?}");

    // 33..35. HOST_ID(), IDENT_SEED(), IDENT_INCR()
    let hid = scalar_val(&mut sess, "SELECT HOST_ID();");
    assert!(matches!(hid, SqlValue::String(s) if !s.is_empty()));
    assert_eq!(
        scalar_val(&mut sess, "SELECT IDENT_SEED('dbo.IdCustom');"),
        SqlValue::Decimal(pockettsql_types::SqlDecimal::new(100, 0).unwrap())
    );
    assert_eq!(
        scalar_val(&mut sess, "SELECT IDENT_INCR('dbo.IdCustom');"),
        SqlValue::Decimal(pockettsql_types::SqlDecimal::new(5, 0).unwrap())
    );

    // 36..38. STRING_ESCAPE(..., 'json')
    assert_eq!(
        scalar_val(&mut sess, "SELECT STRING_ESCAPE(N'a\"b\\c', 'json');"),
        SqlValue::String("a\\\"b\\\\c".into())
    );
    assert_eq!(
        scalar_val(&mut sess, "SELECT STRING_ESCAPE(CHAR(10) + CHAR(13) + CHAR(9), 'json');"),
        SqlValue::String("\\n\\r\\t".into())
    );
    assert_eq!(
        scalar_val(&mut sess, "SELECT STRING_ESCAPE(NULL, 'json');"),
        SqlValue::Null
    );

    // 39..41. BINARY_CHECKSUM(*), case-sensitivity vs CHECKSUM, multi-expr
    sess.execute_batch(
        "CREATE TABLE dbo.BcTest (Id INT, A NVARCHAR(10), B NVARCHAR(10));
         INSERT INTO dbo.BcTest VALUES (1, N'abc', N'xyz'), (2, N'ABC', N'xyz');",
    )
    .unwrap();
    let rs_bc = first_rs(
        sess.execute_batch(
            "SELECT BINARY_CHECKSUM(*), BINARY_CHECKSUM(A, B), CHECKSUM(A) FROM dbo.BcTest ORDER BY Id;",
        )
        .unwrap(),
    );
    assert_ne!(rs_bc.rows[0][0], rs_bc.rows[1][0]); // 'abc' vs 'ABC' differs in BINARY_CHECKSUM(*)
    assert_ne!(rs_bc.rows[0][1], rs_bc.rows[1][1]); // BINARY_CHECKSUM(A, B)
    assert_eq!(rs_bc.rows[0][2], rs_bc.rows[1][2]); // CHECKSUM CI_AS matches

    // 42..43. sys.fn_varbintohexstr & sys.fn_varbintohexsubstring
    assert_eq!(
        scalar_val(&mut sess, "SELECT sys.fn_varbintohexstr(0xDEADBEEF);"),
        SqlValue::String("0xdeadbeef".into())
    );
    assert_eq!(
        scalar_val(
            &mut sess,
            "SELECT sys.fn_varbintohexsubstring(0, 0xDEADBEEF, 2, 2);"
        ),
        SqlValue::String("adbe".into())
    );

    // 44..46. ENCRYPTBYPASSPHRASE / DECRYPTBYPASSPHRASE
    let rs_enc = first_rs(
        sess.execute_batch(
            "DECLARE @ct VARBINARY(MAX) = ENCRYPTBYPASSPHRASE('pw1', 'TopSecret', 1, 'auth42');
             SELECT
                 CAST(DECRYPTBYPASSPHRASE('pw1', @ct, 1, 'auth42') AS VARCHAR(40)),
                 DECRYPTBYPASSPHRASE('wrong', @ct, 1, 'auth42'),
                 DECRYPTBYPASSPHRASE('pw1', @ct, 1, 'bad_auth');",
        )
        .unwrap(),
    );
    assert_eq!(rs_enc.rows[0][0], SqlValue::String("TopSecret".into()));
    assert_eq!(rs_enc.rows[0][1], SqlValue::Null);
    assert_eq!(rs_enc.rows[0][2], SqlValue::Null);

    // 47..48. COLLATIONPROPERTY, TYPEPROPERTY, LOGINPROPERTY, ASSEMBLYPROPERTY
    let rs_props = first_rs(
        sess.execute_batch(
            "SELECT
                 COLLATIONPROPERTY('SQL_Latin1_General_CP1_CI_AS', 'CodePage'),
                 COLLATIONPROPERTY('Turkish_CS_AS', 'ComparisonStyle'),
                 TYPEPROPERTY('nvarchar', 'AllowsNull'),
                 TYPEPROPERTY('decimal', 'Scale'),
                 LOGINPROPERTY('sa', 'IsLocked'),
                 ASSEMBLYPROPERTY('NonExistentAsm', 'Version');",
        )
        .unwrap(),
    );
    assert_eq!(rs_props.rows[0][0], SqlValue::Variant { base_type: Box::new(pockettsql_types::SqlType::Int), value: Box::new(SqlValue::Int(1252)) });
    assert_eq!(rs_props.rows[0][1], SqlValue::Variant { base_type: Box::new(pockettsql_types::SqlType::Int), value: Box::new(SqlValue::Int(196608)) });
    assert_eq!(rs_props.rows[0][2], SqlValue::Int(1));
    assert_eq!(rs_props.rows[0][3], SqlValue::Int(38));
    assert_eq!(rs_props.rows[0][4], SqlValue::Int(0));
    assert_eq!(rs_props.rows[0][5], SqlValue::Null);
}

// ============================================================================
// Group 4 (Scenarios 49..66): ODBC/JDBC Catalog SPs & Full API Cursor RPCs
// ============================================================================
#[test]
fn babelfish_odbc_catalog_sps_and_api_cursors() {
    let (_eng, mut sess) = open_session("BfOdbcCursor");
    sess.execute_batch(
        "CREATE TABLE dbo.Customers (
             CustId INT IDENTITY(1,1) PRIMARY KEY,
             Email NVARCHAR(60) NOT NULL UNIQUE
         );
         CREATE INDEX IX_Customers_Email ON dbo.Customers(Email);
         CREATE TABLE dbo.Orders (
             OrdId INT PRIMARY KEY,
             CustId INT FOREIGN KEY REFERENCES dbo.Customers(CustId),
             Amount INT NOT NULL
         );
         INSERT INTO dbo.Customers (Email) VALUES (N'a@x.com'), (N'b@x.com');
         INSERT INTO dbo.Orders VALUES (10, 1, 100), (20, 2, 200), (30, 1, 300);
         GO
         CREATE PROCEDURE dbo.usp_GetOrders @MinAmt INT AS BEGIN
             SELECT OrdId, Amount FROM dbo.Orders WHERE Amount >= @MinAmt ORDER BY OrdId;
         END;",
    )
    .unwrap();

    // 49..58. All ODBC/JDBC/SSMS catalog SPs
    let rs_dt = first_rs(sess.execute_batch("EXEC sp_datatype_info;").unwrap());
    assert!(rs_dt.rows.len() >= 15);
    let rs_dt4 = first_rs(sess.execute_batch("EXEC sp_datatype_info @data_type = 4;").unwrap());
    // The server has a row for the type, and one for the type with IDENTITY.
    let names: Vec<_> = rs_dt4.rows.iter().map(|row| row[0].to_display_string()).collect();
    assert_eq!(names, ["int", "int identity"]);

    let rs_srv = first_rs(sess.execute_batch("EXEC sp_server_info @attribute_id = 2;").unwrap());
    assert_eq!(rs_srv.rows.len(), 1);

    let rs_stat = first_rs(
        sess.execute_batch("EXEC sp_statistics @table_name = N'Customers';")
            .unwrap(),
    );
    assert!(!rs_stat.rows.is_empty());

    let rs_sc = first_rs(
        sess.execute_batch("EXEC sp_special_columns @table_name = N'Customers';")
            .unwrap(),
    );
    assert_eq!(rs_sc.rows[0][1], SqlValue::String("CustId".into()));

    let rs_procs = first_rs(
        sess.execute_batch("EXEC sp_stored_procedures @sp_name = N'usp_GetOrders';")
            .unwrap(),
    );
    assert_eq!(rs_procs.rows.len(), 1);

    let rs_spcols = first_rs(
        sess.execute_batch("EXEC sp_sproc_columns @procedure_name = N'usp_GetOrders';")
            .unwrap(),
    );
    assert!(!rs_spcols.rows.is_empty());

    let rs_tbls = first_rs(
        sess.execute_batch("EXEC sp_tables @table_name = N'Customers';")
            .unwrap(),
    );
    assert_eq!(rs_tbls.rows.len(), 1);
    let rs_cols = first_rs(
        sess.execute_batch("EXEC sp_columns @table_name = N'Orders';")
            .unwrap(),
    );
    assert_eq!(rs_cols.rows.len(), 3);
    let rs_pk = first_rs(
        sess.execute_batch("EXEC sp_pkeys @table_name = N'Orders';")
            .unwrap(),
    );
    assert_eq!(rs_pk.rows[0][3], SqlValue::String("OrdId".into()));
    let rs_fk = first_rs(
        sess.execute_batch("EXEC sp_fkeys @fktable_name = N'Orders';")
            .unwrap(),
    );
    assert_eq!(rs_fk.rows.len(), 1);
    let rs_lock = first_rs(sess.execute_batch("EXEC sp_lock;").unwrap());
    assert_eq!(rs_lock.columns[0].name, "spid");

    // 59..66. Full API Cursor Lifecycle: sp_cursorprepare -> sp_cursorexecute -> fetch FIRST/NEXT/PREV/LAST/ABSOLUTE/RELATIVE -> sp_cursor_list -> sp_describe_cursor -> sp_cursor UPDATE/DELETE -> close/unprepare
    let prep_out = sess
        .execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(3), // sp_cursorprepare
            params: vec![
                RpcParam::simple(Some("@prepared_handle".into()), SqlValue::Null, SqlType::Int, true),
                RpcParam::simple(Some("@params".into()), SqlValue::Null, SqlType::NVarChar(None), false),
                RpcParam::simple(
                    Some("@stmt".into()),
                    SqlValue::String("SELECT OrdId, Amount FROM dbo.Orders ORDER BY OrdId".into()),
                    SqlType::NVarChar(None),
                    false,
                ),
            ],
        })
        .unwrap();
    let prep_h = prep_out
        .into_iter()
        .find_map(|o| match o {
            ExecOutput::ReturnValue { name, value, .. } if name == "@prepared_handle" => {
                value.as_i64().ok().flatten()
            }
            _ => None,
        })
        .unwrap() as i32;

    let exec_out = sess
        .execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(4), // sp_cursorexecute
            params: vec![
                RpcParam::simple(Some("@prepared_handle".into()), SqlValue::Int(prep_h), SqlType::Int, false),
                RpcParam::simple(Some("@cursor".into()), SqlValue::Null, SqlType::Int, true),
                RpcParam::simple(Some("@scrollopt".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@ccopt".into()), SqlValue::Int(4), SqlType::Int, false),
                RpcParam::simple(Some("@rowcount".into()), SqlValue::Null, SqlType::Int, true),
            ],
        })
        .unwrap();
    let cur_h = exec_out
        .into_iter()
        .find_map(|o| match o {
            ExecOutput::ReturnValue { name, value, .. } if name == "@cursor" => {
                value.as_i64().ok().flatten()
            }
            _ => None,
        })
        .unwrap() as i32;

    // FIRST (1) -> row 10
    let f_first = first_rs(
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(7),
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cur_h), SqlType::Int, false),
                RpcParam::simple(Some("@fetchtype".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@rownum".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@nrows".into()), SqlValue::Int(1), SqlType::Int, false),
            ],
        })
        .unwrap(),
    );
    assert_eq!(f_first.rows[0][0], SqlValue::Int(10));

    // NEXT (2) -> row 20
    let f_next = first_rs(
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(7),
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cur_h), SqlType::Int, false),
                RpcParam::simple(Some("@fetchtype".into()), SqlValue::Int(2), SqlType::Int, false),
                RpcParam::simple(Some("@rownum".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@nrows".into()), SqlValue::Int(1), SqlType::Int, false),
            ],
        })
        .unwrap(),
    );
    assert_eq!(f_next.rows[0][0], SqlValue::Int(20));

    // PREV (4) -> back to row 10
    let f_prev = first_rs(
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(7),
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cur_h), SqlType::Int, false),
                RpcParam::simple(Some("@fetchtype".into()), SqlValue::Int(4), SqlType::Int, false),
                RpcParam::simple(Some("@rownum".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@nrows".into()), SqlValue::Int(1), SqlType::Int, false),
            ],
        })
        .unwrap(),
    );
    assert_eq!(f_prev.rows[0][0], SqlValue::Int(10));

    // LAST (8) -> row 30
    let f_last = first_rs(
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(7),
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cur_h), SqlType::Int, false),
                RpcParam::simple(Some("@fetchtype".into()), SqlValue::Int(8), SqlType::Int, false),
                RpcParam::simple(Some("@rownum".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@nrows".into()), SqlValue::Int(1), SqlType::Int, false),
            ],
        })
        .unwrap(),
    );
    assert_eq!(f_last.rows[0][0], SqlValue::Int(30));

    // ABSOLUTE (16) -> row 2 (OrdId=20)
    let f_abs = first_rs(
        sess.execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(7),
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cur_h), SqlType::Int, false),
                RpcParam::simple(Some("@fetchtype".into()), SqlValue::Int(16), SqlType::Int, false),
                RpcParam::simple(Some("@rownum".into()), SqlValue::Int(2), SqlType::Int, false),
                RpcParam::simple(Some("@nrows".into()), SqlValue::Int(1), SqlType::Int, false),
            ],
        })
        .unwrap(),
    );
    assert_eq!(f_abs.rows[0][0], SqlValue::Int(20));

    // sp_cursor_list + sp_describe_cursor
    let cl = first_rs(
        sess.execute_rpc(RpcCall {
            proc_name: "sp_cursor_list".into(),
            proc_id: None,
            params: vec![],
        })
        .unwrap(),
    );
    assert_eq!(cl.rows.len(), 1);
    let dc = first_rs(
        sess.execute_rpc(RpcCall {
            proc_name: "sp_describe_cursor".into(),
            proc_id: None,
            params: vec![
                RpcParam::simple(Some("@cursor_source".into()), SqlValue::Int(2), SqlType::Int, false),
                RpcParam::simple(Some("@cursor_identity".into()), SqlValue::Int(cur_h), SqlType::Int, false),
            ],
        })
        .unwrap(),
    );
    assert_eq!(dc.rows.len(), 1);

    // Positioned UPDATE via sp_cursor (optype=1, rownum=2 -> OrdId=20)
    sess.execute_rpc(RpcCall {
        proc_name: String::new(),
        proc_id: Some(1), // sp_cursor
        params: vec![
            RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cur_h), SqlType::Int, false),
            RpcParam::simple(Some("@optype".into()), SqlValue::Int(1), SqlType::Int, false),
            RpcParam::simple(Some("@rownum".into()), SqlValue::Int(2), SqlType::Int, false),
            RpcParam::simple(Some("@table".into()), SqlValue::String("dbo.Orders".into()), SqlType::NVarChar(None), false),
            RpcParam::simple(Some("@Amount".into()), SqlValue::Int(999), SqlType::Int, false),
        ],
    })
    .unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT Amount FROM dbo.Orders WHERE OrdId = 20;"),
        SqlValue::Int(999)
    );

    let positioned = |op, table: &str, amount: Option<i64>| {
        let mut params = vec![
            RpcParam::simple(None, SqlValue::Int(cur_h), SqlType::Int, false),
            RpcParam::simple(None, SqlValue::Int(op), SqlType::Int, false),
            RpcParam::simple(None, SqlValue::Int(2), SqlType::Int, false),
            RpcParam::simple(
                None,
                SqlValue::String(table.into()),
                SqlType::NVarChar(None),
                false,
            ),
        ];
        if let Some(amount) = amount {
            params.push(RpcParam::simple(
                Some("@Amount".into()),
                SqlValue::BigInt(amount),
                SqlType::BigInt,
                false,
            ));
        }
        RpcCall {
            proc_name: String::new(),
            proc_id: Some(1),
            params,
        }
    };
    assert_eq!(
        sess.execute_rpc(positioned(1, "dbo.Orders", Some(2147483648)))
            .unwrap_err()
            .number,
        8115
    );
    assert_eq!(
        sess.execute_rpc(positioned(1, "dbo.Customers", Some(1)))
            .unwrap_err()
            .number,
        208
    );
    for op in [16, 33, 34, 1024] {
        assert_eq!(
            sess.execute_rpc(positioned(op, "dbo.Orders", None))
                .unwrap_err()
                .number,
            50000
        );
    }
    assert_eq!(
        scalar_val(&mut sess, "SELECT Amount FROM dbo.Orders WHERE OrdId=20"),
        SqlValue::Int(999)
    );
    sess.execute_batch("UPDATE dbo.Orders SET Amount=123 WHERE OrdId=20")
        .unwrap();
    assert_eq!(
        sess.execute_rpc(positioned(2, "dbo.Orders", None))
            .unwrap_err()
            .number,
        16934
    );
    assert_eq!(
        scalar_val(&mut sess, "SELECT Amount FROM dbo.Orders WHERE OrdId=20"),
        SqlValue::Int(123)
    );
    sess.execute_batch("UPDATE dbo.Orders SET Amount=999 WHERE OrdId=20")
        .unwrap();
    sess.execute_rpc(positioned(2, "dbo.Orders", None)).unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT COUNT(*) FROM dbo.Orders WHERE OrdId=20"),
        SqlValue::Int(0)
    );

    let mut insert = positioned(4, "dbo.Orders", Some(888));
    insert.params.push(RpcParam::simple(
        Some("@OrdId".into()),
        SqlValue::Int(40),
        SqlType::Int,
        false,
    ));
    sess.execute_rpc(insert).unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT Amount FROM dbo.Orders WHERE OrdId=40"),
        SqlValue::Int(888)
    );
    let mut invalid = positioned(1, "dbo.Orders", Some(1));
    invalid.params[0].value = SqlValue::BigInt(i64::from(cur_h) + (1_i64 << 32));
    assert_eq!(sess.execute_rpc(invalid).unwrap_err().number, 8115);

    // Close + Unprepare
    sess.execute_rpc(RpcCall {
        proc_name: String::new(),
        proc_id: Some(9), // sp_cursorclose
        params: vec![RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cur_h), SqlType::Int, false)],
    })
    .unwrap();
    sess.execute_rpc(RpcCall {
        proc_name: String::new(),
        proc_id: Some(6), // sp_cursorunprepare
        params: vec![RpcParam::simple(Some("@prepared_handle".into()), SqlValue::Int(prep_h), SqlType::Int, false)],
    })
    .unwrap();
}

// ============================================================================
// Group 5 (Scenarios 67..84): Constraints, OPENQUERY, Partitioning, Roles, Cache
// ============================================================================
#[test]
fn babelfish_constraints_openquery_partitioning_roles_and_cache() {
    struct MockRemote;
    impl LinkedServerClient for MockRemote {
        fn execute_query(
            &self,
            _cfg: &LinkedServerConfig,
            sql: &str,
        ) -> Result<ResultSet, SqlError> {
            assert!(sql.contains("RemoteItems"));
            Ok(ResultSet {
                columns: vec![
                    ColumnMeta::new("ItemId", SqlType::Int, false, false),
                    ColumnMeta::new("Label", SqlType::NVarChar(Some(40)), false, false),
                ],
                rows: vec![
                    vec![SqlValue::Int(1), SqlValue::String("Alpha".into())],
                    vec![SqlValue::Int(2), SqlValue::String("Beta".into())],
                ],
            })
        }
    }

    let inst = Instance::in_memory().unwrap();
    inst.set_linked_server_client(Some(Arc::new(MockRemote)));
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();
    sess.execute_batch("CREATE DATABASE BfWave4; GO USE BfWave4;")
        .unwrap();

    // 67..72. NOCHECK / WITH NOCHECK CHECK / WITH CHECK CHECK (Msg 547) / ADD WITH NOCHECK
    sess.execute_batch(
        "CREATE TABLE dbo.Parent (Id INT PRIMARY KEY);
         INSERT INTO dbo.Parent VALUES (1);
         CREATE TABLE dbo.Child (
             Id INT PRIMARY KEY,
             ParentId INT CONSTRAINT FK_Child_Parent FOREIGN KEY REFERENCES dbo.Parent(Id),
             Qty INT CONSTRAINT CK_Child_Qty CHECK (Qty > 0)
         );
         ALTER TABLE dbo.Child NOCHECK CONSTRAINT ALL;
         INSERT INTO dbo.Child VALUES (10, 999, -5);",
    )
    .unwrap();
    sess.execute_batch("ALTER TABLE dbo.Child WITH NOCHECK CHECK CONSTRAINT ALL;")
        .unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT CAST(is_not_trusted AS INT) FROM sys.foreign_keys WHERE name = 'FK_Child_Parent';"),
        SqlValue::Int(1)
    );
    assert_eq!(
        scalar_val(&mut sess, "SELECT CAST(is_not_trusted AS INT) FROM sys.check_constraints WHERE name = 'CK_Child_Qty';"),
        SqlValue::Int(1)
    );
    assert_eq!(
        sess.execute_batch("INSERT INTO dbo.Child VALUES (11, 888, 5);").unwrap_err().number,
        547
    );
    assert_eq!(
        sess.execute_batch("ALTER TABLE dbo.Child WITH CHECK CHECK CONSTRAINT ALL;")
            .unwrap_err()
            .number,
        547
    );
    sess.execute_batch("DELETE FROM dbo.Child WHERE Id = 10; ALTER TABLE dbo.Child WITH CHECK CHECK CONSTRAINT ALL;")
        .unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT CAST(is_not_trusted AS INT) FROM sys.foreign_keys WHERE name = 'FK_Child_Parent';"),
        SqlValue::Int(0)
    );
    // ADD CONSTRAINT WITH NOCHECK allows pre-existing bad rows while marking untrusted
    sess.execute_batch(
        "CREATE TABLE dbo.Legacy (Id INT, Score INT);
         INSERT INTO dbo.Legacy VALUES (1, -10);
         ALTER TABLE dbo.Legacy WITH NOCHECK ADD CONSTRAINT CK_Legacy_Pos CHECK (Score > 0);",
    )
    .unwrap();
    assert_eq!(
        scalar_val(&mut sess, "SELECT CAST(is_not_trusted AS INT) FROM sys.check_constraints WHERE name = 'CK_Legacy_Pos';"),
        SqlValue::Int(1)
    );

    // 73..74. OPENQUERY joined with local table
    sess.execute_batch(
        "EXEC sp_addlinkedserver @server = N'BF_LINKED', @srvproduct = N'mssql', @provider = N'MSOLEDBSQL', @datasrc = N'127.0.0.1,1433';
         CREATE TABLE dbo.LocalMap (ItemId INT PRIMARY KEY, Price INT);
         INSERT INTO dbo.LocalMap VALUES (1, 50), (2, 80);",
    )
    .unwrap();
    let rs_oq = first_rs(
        sess.execute_batch(
            "SELECT oq.ItemId, oq.Label, lm.Price
             FROM OPENQUERY(BF_LINKED, 'SELECT ItemId, Label FROM dbo.RemoteItems') AS oq
             INNER JOIN dbo.LocalMap lm ON lm.ItemId = oq.ItemId
             ORDER BY oq.ItemId;",
        )
        .unwrap(),
    );
    assert_eq!(rs_oq.rows.len(), 2);
    assert_eq!(rs_oq.rows[0][1], SqlValue::String("Alpha".into()));
    assert_eq!(rs_oq.rows[1][2], SqlValue::Int(80));

    // 75..78. Partitioning (RANGE LEFT & RANGE RIGHT + boundary checks + NULL + sys.partition_* + DROP)
    sess.execute_batch(
        "CREATE PARTITION FUNCTION pf_l (INT) AS RANGE LEFT FOR VALUES (10, 20);
         CREATE PARTITION FUNCTION pf_r (INT) AS RANGE RIGHT FOR VALUES (10, 20);
         CREATE PARTITION SCHEME ps_l AS PARTITION pf_l ALL TO ([PRIMARY]);",
    )
    .unwrap();
    let rs_part = first_rs(
        sess.execute_batch(
            "SELECT $PARTITION.pf_l(NULL), $PARTITION.pf_l(10), $PARTITION.pf_l(11), $PARTITION.pf_l(20), $PARTITION.pf_l(21),
                    $PARTITION.pf_r(9), $PARTITION.pf_r(10), $PARTITION.pf_r(19), $PARTITION.pf_r(20);",
        )
        .unwrap(),
    );
    assert_eq!(rs_part.rows[0][0], SqlValue::Int(1)); // NULL -> first partition
    assert_eq!(rs_part.rows[0][1], SqlValue::Int(1)); // LEFT boundary 10 -> P1
    assert_eq!(rs_part.rows[0][2], SqlValue::Int(2));
    assert_eq!(rs_part.rows[0][3], SqlValue::Int(2));
    assert_eq!(rs_part.rows[0][4], SqlValue::Int(3));
    assert_eq!(rs_part.rows[0][5], SqlValue::Int(1));
    assert_eq!(rs_part.rows[0][6], SqlValue::Int(2)); // RIGHT boundary 10 -> P2
    assert_eq!(rs_part.rows[0][7], SqlValue::Int(2));
    assert_eq!(rs_part.rows[0][8], SqlValue::Int(3));
    sess.execute_batch("DROP PARTITION SCHEME ps_l; DROP PARTITION FUNCTION pf_l; DROP PARTITION FUNCTION pf_r;")
        .unwrap();

    // 79..82. Fixed DB roles + dbo ownership chaining + sp_executesql chain break
    sess.execute_batch(
        "CREATE USER bf_reader WITHOUT LOGIN;
         EXEC sp_addrolemember N'db_datareader', N'bf_reader';
GO
         CREATE PROCEDURE dbo.usp_ReadParent AS BEGIN SELECT COUNT(*) FROM dbo.Parent; END;
GO
         CREATE PROCEDURE dbo.usp_DynParent AS BEGIN EXEC sp_executesql N'SELECT COUNT(*) FROM dbo.Parent'; END;
GO
         GRANT EXECUTE ON dbo.usp_ReadParent TO bf_reader;
         GRANT EXECUTE ON dbo.usp_DynParent TO bf_reader;
         EXEC sp_addrolemember N'db_denydatareader', N'bf_reader';",
    )
    .unwrap();
    sess.execute_batch("EXECUTE AS USER = 'bf_reader';").unwrap();
    assert_eq!(
        sess.execute_batch("SELECT COUNT(*) FROM dbo.Parent;").unwrap_err().number,
        229
    );
    assert_eq!(scalar_val(&mut sess, "EXEC dbo.usp_ReadParent;"), SqlValue::Int(1));
    assert_eq!(
        sess.execute_batch("EXEC dbo.usp_DynParent;").unwrap_err().number,
        229
    );
    assert_eq!(
        sess.execute_batch("CREATE TABLE dbo.NoDdl (Id INT);").unwrap_err().number,
        262
    );
    sess.execute_batch("REVERT;").unwrap();

    // 83..84. db_ddladmin permission + DDL cache invalidation across ALTER PROCEDURE & ALTER TABLE
    sess.execute_batch(
        "CREATE USER bf_ddl WITHOUT LOGIN;
         EXEC sp_addrolemember N'db_ddladmin', N'bf_ddl';
         EXECUTE AS USER = 'bf_ddl';
         CREATE TABLE dbo.DdlTbl (Id INT);
         REVERT;
         GO
         CREATE PROCEDURE dbo.usp_Cached AS BEGIN SELECT 1 AS V; END;
         EXEC dbo.usp_Cached;",
    )
    .unwrap();
    sess.execute_batch("ALTER PROCEDURE dbo.usp_Cached AS BEGIN SELECT 2 AS V; END;")
        .unwrap();
    assert_eq!(scalar_val(&mut sess, "EXEC dbo.usp_Cached;"), SqlValue::Int(2));
}

// ============================================================================
// Group 6 (Scenarios 85..102): Core Babelfish T-SQL Feature Compatibility
// ============================================================================
#[test]
fn babelfish_core_tsql_compat_suite() {
    let (_eng, mut sess) = open_session("BfCoreTsql");

    // 85..86. Collations (CI_AS vs CS_AS, Turkish I/ı, explicit COLLATE override)
    let rs_col = first_rs(
        sess.execute_batch(
            "SELECT
                 CASE WHEN N'abc' COLLATE SQL_Latin1_General_CP1_CI_AS = N'ABC' COLLATE SQL_Latin1_General_CP1_CI_AS THEN 1 ELSE 0 END,
                 CASE WHEN N'abc' COLLATE SQL_Latin1_General_CP1_CS_AS = N'ABC' COLLATE SQL_Latin1_General_CP1_CS_AS THEN 1 ELSE 0 END,
                 CASE WHEN N'I' COLLATE Turkish_CI_AS = N'ı' COLLATE Turkish_CI_AS THEN 1 ELSE 0 END,
                 CASE WHEN N'a' = N'a   ' THEN 1 ELSE 0 END;",
        )
        .unwrap(),
    );
    assert_eq!(rs_col.rows[0][0], SqlValue::Int(1));
    assert_eq!(rs_col.rows[0][1], SqlValue::Int(0));
    assert_eq!(rs_col.rows[0][2], SqlValue::Int(1));
    assert_eq!(rs_col.rows[0][3], SqlValue::Int(1)); // ANSI blank padding

    // 87..88. TRY/CATCH + XACT_STATE + THROW
    let rs_xs = caught_result(
        sess.execute_batch(
            "CREATE TABLE dbo.TxLog (Id INT PRIMARY KEY);
             SET XACT_ABORT ON;
             BEGIN TRY
                 BEGIN TRAN;
                 INSERT INTO dbo.TxLog VALUES (1);
                 SELECT 1/0;
             END TRY
             BEGIN CATCH
                 SELECT XACT_STATE();
                 IF XACT_STATE() <> 0 ROLLBACK TRAN;
             END CATCH
             SET XACT_ABORT OFF;",
        )
        .unwrap(),
    );
    assert_eq!(rs_xs.rows[0][0], SqlValue::SmallInt(-1));
    assert!(sess.execute_batch("THROW 50010, N'Custom throw', 1;").is_err());

    // 89..90. MERGE with MATCHED, NOT MATCHED BY TARGET, NOT MATCHED BY SOURCE + OUTPUT $action
    sess.execute_batch(
        "CREATE TABLE dbo.MTarget (Id INT PRIMARY KEY, Val NVARCHAR(20));
         INSERT INTO dbo.MTarget VALUES (1, N'old1'), (2, N'del2');
         CREATE TABLE dbo.MSource (Id INT PRIMARY KEY, Val NVARCHAR(20));
         INSERT INTO dbo.MSource VALUES (1, N'new1'), (3, N'ins3');",
    )
    .unwrap();
    let rs_m = first_rs(
        sess.execute_batch(
            "DECLARE @actions TABLE (Act NVARCHAR(10), TId INT);
             MERGE dbo.MTarget AS T
             USING dbo.MSource AS S ON T.Id = S.Id
             WHEN MATCHED THEN UPDATE SET T.Val = S.Val
             WHEN NOT MATCHED BY TARGET THEN INSERT (Id, Val) VALUES (S.Id, S.Val)
             WHEN NOT MATCHED BY SOURCE THEN DELETE
             OUTPUT $action, COALESCE(INSERTED.Id, DELETED.Id) INTO @actions;
             SELECT Act, TId FROM @actions ORDER BY TId;",
        )
        .unwrap(),
    );
    assert_eq!(rs_m.rows.len(), 3);
    assert_eq!(rs_m.rows[0][0], SqlValue::String("UPDATE".into()));
    assert_eq!(rs_m.rows[1][0], SqlValue::String("DELETE".into()));
    assert_eq!(rs_m.rows[2][0], SqlValue::String("INSERT".into()));

    // 91..92. CROSS APPLY & OUTER APPLY with inline TVF + PIVOT / UNPIVOT
    sess.execute_batch(
        "CREATE FUNCTION dbo.fn_Pair(@x INT) RETURNS TABLE AS RETURN (SELECT @x * 10 AS Scaled);
         GO
         CREATE TABLE dbo.Sales (Yr INT, Q NVARCHAR(4), Amt INT);
         INSERT INTO dbo.Sales VALUES (2025, N'Q1', 10), (2025, N'Q2', 20);",
    )
    .unwrap();
    let rs_app = first_rs(
        sess.execute_batch(
            "SELECT m.Id, p.Scaled FROM dbo.MTarget m CROSS APPLY dbo.fn_Pair(m.Id) p ORDER BY m.Id;",
        )
        .unwrap(),
    );
    assert_eq!(rs_app.rows[0][1], SqlValue::Int(10));
    assert_eq!(rs_app.rows[1][1], SqlValue::Int(30));

    let rs_piv = first_rs(
        sess.execute_batch(
            "SELECT Yr, [Q1], [Q2] FROM dbo.Sales PIVOT (SUM(Amt) FOR Q IN ([Q1], [Q2])) AS pv;",
        )
        .unwrap(),
    );
    assert_eq!(rs_piv.rows[0][1], SqlValue::Int(10));
    assert_eq!(rs_piv.rows[0][2], SqlValue::Int(20));

    let rs_unpiv = first_rs(
        sess.execute_batch(
            "SELECT Yr, Q, Amt FROM (SELECT 2025 AS Yr, 10 AS Q1, 20 AS Q2) src UNPIVOT (Amt FOR Q IN (Q1, Q2)) u ORDER BY Q;",
        )
        .unwrap(),
    );
    assert_eq!(rs_unpiv.rows.len(), 2);

    // 93..96. FOR JSON PATH + OPENJSON + FOR XML PATH + xml.nodes()
    let json_s = scalar_val(
        &mut sess,
        "SELECT Id, Val FROM dbo.MTarget ORDER BY Id FOR JSON PATH;",
    )
    .to_display_string();
    let rs_oj = first_rs(
        sess.execute_batch(&format!(
            "SELECT Id, Val FROM OPENJSON(N'{json_s}') WITH (Id INT '$.Id', Val NVARCHAR(20) '$.Val') ORDER BY Id;"
        ))
        .unwrap(),
    );
    assert_eq!(rs_oj.rows.len(), 2);

    let rs_xml = first_rs(
        sess.execute_batch(
            "DECLARE @x XML = (SELECT Id AS [@id], Val AS [name] FROM dbo.MTarget ORDER BY Id FOR XML PATH('item'), ROOT('items'), TYPE);
             SELECT T.c.value('@id', 'INT') AS Id, T.c.value('(name)[1]', 'NVARCHAR(20)') AS Val
             FROM @x.nodes('/items/item') AS T(c);",
        )
        .unwrap(),
    );
    assert_eq!(rs_xml.rows.len(), 2);
    assert_eq!(rs_xml.rows[0][0], SqlValue::Int(1));

    // 97..98. AT TIME ZONE + DATETIMEOFFSET + SWITCHOFFSET + Window frames
    let rs_tz = first_rs(
        sess.execute_batch(
            "DECLARE @dto DATETIMEOFFSET = TODATETIMEOFFSET('2026-07-01 12:00:00', '+00:00');
             SELECT DATEPART(TZOFFSET, SWITCHOFFSET(@dto, '+03:00')),
                    DATEPART(TZOFFSET, CAST('2026-07-01 12:00:00' AS DATETIME2) AT TIME ZONE 'UTC' AT TIME ZONE 'Eastern Standard Time');",
        )
        .unwrap(),
    );
    assert_eq!(rs_tz.rows[0][0], SqlValue::Int(180));
    assert_eq!(rs_tz.rows[0][1], SqlValue::Int(-240));

    let rs_win = first_rs(
        sess.execute_batch(
            "SELECT Id,
                    SUM(Id) OVER (ORDER BY Id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW),
                    LAG(Id, 1, 0) OVER (ORDER BY Id)
             FROM (VALUES (1), (2), (3)) AS t(Id)
             ORDER BY Id;",
        )
        .unwrap(),
    );
    assert_eq!(rs_win.rows[2][1], SqlValue::Int(5)); // 2 + 3
    assert_eq!(rs_win.rows[0][2], SqlValue::Int(0));

    // 99..102. TVP, MSTVF, Recursive CTE, OUTPUT INTO @table
    sess.execute_batch(
        "CREATE TYPE dbo.IntList AS TABLE (N INT);
         GO
         CREATE PROCEDURE dbo.usp_SumTvp @List dbo.IntList READONLY AS BEGIN
             SELECT SUM(N) FROM @List;
         END;
         GO
         CREATE FUNCTION dbo.fn_Seq(@Max INT) RETURNS @out TABLE (N INT) AS BEGIN
             DECLARE @i INT = 1;
             WHILE @i <= @Max BEGIN INSERT INTO @out VALUES (@i); SET @i = @i + 1; END
             RETURN;
         END;",
    )
    .unwrap();
    assert_eq!(
        scalar_val(
            &mut sess,
            "DECLARE @p dbo.IntList; INSERT INTO @p VALUES (4), (5), (6); EXEC dbo.usp_SumTvp @p;"
        ),
        SqlValue::Int(15)
    );
    assert_eq!(
        scalar_val(&mut sess, "SELECT COUNT(*) FROM dbo.fn_Seq(4);"),
        SqlValue::Int(4)
    );
    assert_eq!(
        scalar_val(
            &mut sess,
            "WITH R AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM R WHERE n < 5) SELECT SUM(n) FROM R;"
        ),
        SqlValue::Int(15)
    );
    let rs_out = first_rs(
        sess.execute_batch(
            "DECLARE @ins TABLE (Id INT);
             CREATE TABLE dbo.OutT (Id INT);
             INSERT INTO dbo.OutT OUTPUT INSERTED.Id INTO @ins VALUES (77);
             SELECT Id FROM @ins;",
        )
        .unwrap(),
    );
    assert_eq!(rs_out.rows[0][0], SqlValue::Int(77));
}

// ============================================================================
// Group 7 (Scenarios 103..108): Live MS-TDS Wire RPCs & sp_reset_connection
// ============================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn babelfish_live_tds_wire_rpcs_and_reset_connection() {
    let base = std::env::temp_dir().join(format!("pockettsql_bf_tds_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let (addr, _bound, handle) = start_server_with_shutdown(
        ServerOptions {
            addr: "127.0.0.1:0".parse().unwrap(),
            storage: ServerStorage::Directory(base.clone()),
            sa_password: Some("BfWirePass!2026".into()),
            ..Default::default()
        },
        rx,
    )
    .await
    .unwrap();

    let mut stream = tds_connect(addr, "BfWirePass!2026", "master").await;

    // A prepared lookup belongs to the session after RESETCONNECTION.
    // Resolving the handle first would execute a previous borrower's SQL.
    let setup = exec_tds(&mut stream, "CREATE TABLE ResetProbe(id INT PRIMARY KEY)").await;
    assert!(extract_errors(&setup).is_empty());
    for (status, fragmented) in [(8u8, false), (16, false), (8, true), (16, true)] {
        let mut params = Vec::new();
        push_rpc_int(&mut params, "@handle", None, true);
        push_rpc_nvarchar(&mut params, "@params", Some(""), false);
        push_rpc_nvarchar(&mut params, "@stmt", Some("INSERT ResetProbe VALUES(1)"), false);
        let prepare = build_rpc_pkt_procid(11, &params);
        write_tds_message(&mut stream, PacketType::Rpc, 0, 4096, &prepare).await.unwrap();
        let (_, _, response) = read_tds_message(&mut stream).await.unwrap().unwrap();
        let handle = extract_first_return_i32(&response, "@handle").unwrap();
        params.clear();
        push_rpc_int(&mut params, "@handle", Some(handle), false);
        let execute = build_rpc_pkt_procid(12, &params);
        let mut packet = Vec::new();
        let mut chunks = execute.chunks(if fragmented { 11 } else { execute.len() }).peekable();
        let mut id = 1u8;
        while let Some(chunk) = chunks.next() {
            let flags = if id == 1 { status } else { 0 };
            packet.extend_from_slice(&[PacketType::Rpc as u8, flags | u8::from(chunks.peek().is_none())]);
            packet.extend_from_slice(&u16::try_from(8 + chunk.len()).unwrap().to_be_bytes());
            packet.extend_from_slice(&[0, 0, id, 0]);
            packet.extend_from_slice(chunk);
            id += 1;
        }
        tokio::io::AsyncWriteExt::write_all(&mut stream, &packet).await.unwrap();
        let (_, _, response) = read_tds_message(&mut stream).await.unwrap().unwrap();
        let errors = extract_errors(&response);
        assert!(errors.iter().any(|(code, _)| *code == 8179), "reset {status}: {errors:?}");
    }

    // Any escaped insert would make this fail the primary-key constraint.
    let probe = exec_tds(&mut stream, "INSERT ResetProbe VALUES(1)").await;
    assert!(extract_errors(&probe).is_empty());

    // 103. Dirty session state over live TDS
    let setup_resp = exec_tds(
        &mut stream,
        "CREATE DATABASE BfTdsDb;
         USE BfTdsDb;
         CREATE TABLE dbo.TdsItems (Id INT PRIMARY KEY, Val NVARCHAR(30));
         INSERT INTO dbo.TdsItems VALUES (1, N'A'), (2, N'B');
         SET DATEFIRST 1;
         SET CONTEXT_INFO 0xCAFEBABE;
         CREATE TABLE #tmp_bf (x INT);
         INSERT INTO #tmp_bf VALUES (42);
         BEGIN TRAN;",
    )
    .await;
    assert!(extract_errors(&setup_resp).is_empty(), "setup errs: {:?}", extract_errors(&setup_resp));

    // 104. sp_reset_connection RPC over wire resets SET options, CONTEXT_INFO, temp table, and open transaction
    let reset_pkt = build_rpc_pkt_named("sp_reset_connection", &[]);
    write_tds_message(&mut stream, PacketType::Rpc, 0, 4096, &reset_pkt)
        .await
        .unwrap();
    let (_, _, reset_resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
    assert!(extract_errors(&reset_resp).is_empty(), "reset errs: {:?}", extract_errors(&reset_resp));

    let check_resp = exec_tds(
        &mut stream,
        "SELECT @@DATEFIRST, CASE WHEN CONTEXT_INFO() IS NULL THEN 1 ELSE 0 END, @@TRANCOUNT;",
    )
    .await;
    assert!(extract_errors(&check_resp).is_empty());
    let tmp_err = exec_tds(&mut stream, "SELECT x FROM #tmp_bf;").await;
    let errs = extract_errors(&tmp_err);
    assert!(errs.iter().any(|(n, _)| *n == 208), "expected #tmp_bf dropped (Msg 208), got {errs:?}");
    // Switch back to BfTdsDb (sp_reset_connection restores login's default DB 'master')
    let use_resp = exec_tds(&mut stream, "USE BfTdsDb;").await;
    assert!(extract_errors(&use_resp).is_empty());

    // 105..106. sp_datatype_info & sp_server_info over live MS-TDS RPC
    let mut dt_params = Vec::new();
    push_rpc_int(&mut dt_params, "@data_type", Some(4), false);
    let dt_pkt = build_rpc_pkt_named("sp_datatype_info", &dt_params);
    write_tds_message(&mut stream, PacketType::Rpc, 0, 4096, &dt_pkt)
        .await
        .unwrap();
    let (_, _, dt_resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
    assert!(extract_errors(&dt_resp).is_empty());
    assert!(dt_resp.contains(&0x81), "expected COLMETADATA from sp_datatype_info");

    let srv_pkt = build_rpc_pkt_named("sp_server_info", &[]);
    write_tds_message(&mut stream, PacketType::Rpc, 0, 4096, &srv_pkt)
        .await
        .unwrap();
    let (_, _, srv_resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
    assert!(extract_errors(&srv_resp).is_empty());
    assert!(srv_resp.contains(&0x81));

    // 107..108. Live MS-TDS ProcID API cursors (sp_cursoropen=2 -> sp_cursorfetch=7 -> sp_cursorclose=9)
    let mut open_params = Vec::new();
    push_rpc_int(&mut open_params, "@cursor", None, true);
    push_rpc_nvarchar(
        &mut open_params,
        "@stmt",
        Some("SELECT Id, Val FROM dbo.TdsItems ORDER BY Id"),
        false,
    );
    push_rpc_int(&mut open_params, "@scrollopt", Some(1), false);
    push_rpc_int(&mut open_params, "@ccopt", Some(1), false);
    push_rpc_int(&mut open_params, "@rowcount", None, true);
    let open_pkt = build_rpc_pkt_procid(2, &open_params);
    write_tds_message(&mut stream, PacketType::Rpc, 0, 4096, &open_pkt)
        .await
        .unwrap();
    let (_, _, open_resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
    assert!(extract_errors(&open_resp).is_empty(), "cursoropen errs: {:?}", extract_errors(&open_resp));
    let cur_h = extract_first_return_i32(&open_resp, "@cursor")
        .expect("expected @cursor handle returned via MS-TDS RETURNVALUE");

    let mut fetch_params = Vec::new();
    push_rpc_int(&mut fetch_params, "@cursor", Some(cur_h), false);
    push_rpc_int(&mut fetch_params, "@fetchtype", Some(2), false); // NEXT
    push_rpc_int(&mut fetch_params, "@rownum", Some(1), false);
    push_rpc_int(&mut fetch_params, "@nrows", Some(2), false);
    let fetch_pkt = build_rpc_pkt_procid(7, &fetch_params);
    write_tds_message(&mut stream, PacketType::Rpc, 0, 4096, &fetch_pkt)
        .await
        .unwrap();
    let (_, _, fetch_resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
    assert!(extract_errors(&fetch_resp).is_empty(), "cursorfetch errs: {:?}", extract_errors(&fetch_resp));
    assert!(fetch_resp.contains(&0x81), "expected COLMETADATA from sp_cursorfetch");

    let mut close_params = Vec::new();
    push_rpc_int(&mut close_params, "@cursor", Some(cur_h), false);
    let close_pkt = build_rpc_pkt_procid(9, &close_params);
    write_tds_message(&mut stream, PacketType::Rpc, 0, 4096, &close_pkt)
        .await
        .unwrap();
    let (_, _, close_resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
    assert!(extract_errors(&close_resp).is_empty());

    drop(stream);
    let _ = tx.send(true);
    let _ = handle.await;
    let _ = std::fs::remove_dir_all(&base);
}

fn caught_scalar(sess: &mut Session, sql: &str) -> SqlValue {
    caught_result(sess.execute_batch(sql).unwrap()).rows[0][0].clone()
}

// The failed SELECT publishes its schema before control reaches CATCH.
fn caught_result(outputs: Vec<ExecOutput>) -> pockettsql_types::ResultSet {
    let mut sets = outputs.into_iter().filter_map(|out| match out {
        ExecOutput::ResultSet(rs) => Some(rs),
        _ => None,
    });
    let failed = sets.next().expect("missing failed SELECT metadata");
    assert_eq!(failed.columns.len(), 1);
    assert!(failed.rows.is_empty());
    let caught = sets.next().expect("missing handler result");
    assert!(sets.next().is_none());
    caught
}
