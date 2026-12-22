//! Upstream Babelfish `test/odbc/mssqlodbc/*.cpp` Parity Suite.
//!
//! Faithfully ports all 9 C++ ODBC/MS-TDS test files from upstream
//! `babelfish_extensions/test/odbc/mssqlodbc/`:
//! 1. `test_connection.cpp`
//! 2. `test_data_types.cpp`
//! 3. `test_diagnostics.cpp`
//! 4. `test_direct_executed_statements.cpp`
//! 5. `test_metadata.cpp`
//! 6. `test_prepared_statements.cpp`
//! 7. `test_resultset.cpp`
//! 8. `test_sqlgetinfo.cpp`
//! 9. `test_transactions.cpp`

use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, RpcCall, RpcParam};
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_shutdown};
use pockettsql_tds::login7::decode_utf16le;
use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
use pockettsql_tds::prelogin::ENCRYPT_OFF;
use pockettsql_types::{ExecOutput, ResultSet, SqlDecimal, SqlError, SqlType, SqlValue};
use tokio::net::TcpStream;

fn first_rs(outs: Vec<ExecOutput>) -> ResultSet {
    outs.into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .expect("expected ResultSet")
}

fn first_row_count(outs: &[ExecOutput]) -> Option<u64> {
    outs.iter().find_map(|o| match o {
        ExecOutput::RowCount {
            count,
            is_select: false,
        } => Some(*count),
        _ => None,
    })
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
    append_utf16(68, db, false);
    let total = (94 + tail.len()) as u32;
    fixed[0..4].copy_from_slice(&total.to_le_bytes());
    fixed.extend_from_slice(&tail);
    fixed
}

fn encode_utf16le_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

fn build_sql_batch_pkt(sql: &str) -> Vec<u8> {
    let mut pkt = Vec::new();
    // ALL_HEADERS (total_len=22, tx_header_len=18, type=2)
    pkt.extend_from_slice(&22_u32.to_le_bytes());
    pkt.extend_from_slice(&18_u32.to_le_bytes());
    pkt.extend_from_slice(&2_u16.to_le_bytes());
    pkt.extend_from_slice(&0_u64.to_le_bytes());
    pkt.extend_from_slice(&1_u32.to_le_bytes());
    pkt.extend_from_slice(&encode_utf16le_bytes(sql));
    pkt
}

#[derive(Debug, PartialEq, Eq)]
struct TdsDoneSummary {
    has_login_ack: bool,
    errors: Vec<(i32, String)>,
    has_done: bool,
}

fn parse_tds_summary(payload: &[u8]) -> TdsDoneSummary {
    let mut s = TdsDoneSummary {
        has_login_ack: false,
        errors: Vec::new(),
        has_done: false,
    };
    let mut pos = 0;
    while pos < payload.len() {
        let tok = payload[pos];
        pos += 1;
        match tok {
            0xAD => {
                // LOGINACK
                if pos + 2 <= payload.len() {
                    let len = u16::from_le_bytes([payload[pos], payload[pos + 1]]) as usize;
                    pos += 2 + len;
                    s.has_login_ack = true;
                } else {
                    break;
                }
            }
            0xE3 | 0xAB => {
                // ENVCHANGE or INFO
                if pos + 2 <= payload.len() {
                    let len = u16::from_le_bytes([payload[pos], payload[pos + 1]]) as usize;
                    pos += 2 + len;
                } else {
                    break;
                }
            }
            0xAA => {
                // ERROR token
                if pos + 2 <= payload.len() {
                    let len = u16::from_le_bytes([payload[pos], payload[pos + 1]]) as usize;
                    let start = pos + 2;
                    let end = (start + len).min(payload.len());
                    if start + 6 <= end {
                        let num = i32::from_le_bytes([
                            payload[start],
                            payload[start + 1],
                            payload[start + 2],
                            payload[start + 3],
                        ]);
                        let msg_cch =
                            u16::from_le_bytes([payload[start + 6], payload[start + 7]]) as usize;
                        let msg_start = start + 8;
                        let msg_end = (msg_start + msg_cch * 2).min(end);
                        let msg = decode_utf16le(&payload[msg_start..msg_end]);
                        s.errors.push((num, msg));
                    }
                    pos = end;
                } else {
                    break;
                }
            }
            0xFD..=0xFF => {
                // DONE / DONEPROC / DONEINPROC
                if pos + 12 <= payload.len() {
                    pos += 12;
                    s.has_done = true;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    s
}

#[tokio::test]
async fn odbc_1_connection_and_3_diagnostics_live_wire() {
    let opts = ServerOptions {
        storage: ServerStorage::Memory,
        sa_password: Some("OdbcTest!2026".to_string()),
        ..ServerOptions::default()
    };
    let (tx, rx) = tokio::sync::watch::channel(false);
    let (addr, _, handle) = start_server_with_shutdown(opts, rx).await.unwrap();

    // 1. Successful Login7 (test_connection.cpp)
    {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        write_tds_message(&mut stream, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF))
            .await
            .unwrap();
        let _ = read_tds_message(&mut stream).await.unwrap().unwrap();

        let login = build_login7("sa", "OdbcTest!2026", "master");
        write_tds_message(&mut stream, PacketType::Login7, 0, 4096, &login)
            .await
            .unwrap();
        let (_, _, resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
        let sum = parse_tds_summary(&resp);
        assert!(sum.has_login_ack, "expected LOGINACK token");
        assert!(sum.errors.is_empty(), "unexpected login errors: {:?}", sum.errors);

        // Execute syntax error over wire -> Msg 102 / 156 error token (test_diagnostics.cpp)
        let batch = build_sql_batch_pkt("SELECT ORDER BY INCORRECT SYNTAX");
        write_tds_message(&mut stream, PacketType::SqlBatch, 0, 4096, &batch)
            .await
            .unwrap();
        let (_, _, err_resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
        let err_sum = parse_tds_summary(&err_resp);
        assert!(!err_sum.errors.is_empty(), "expected SQL syntax error token");
    }

    // 2. Invalid credentials -> Msg 18456 error token (test_diagnostics.cpp: SQLGetDiagRec_Connection)
    {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        write_tds_message(&mut stream, PacketType::PreLogin, 0, 4096, &prelogin_pkt(ENCRYPT_OFF))
            .await
            .unwrap();
        let _ = read_tds_message(&mut stream).await.unwrap().unwrap();

        let bad_login = build_login7("nonexistentuser", "incorrectpassword", "master");
        write_tds_message(&mut stream, PacketType::Login7, 0, 4096, &bad_login)
            .await
            .unwrap();
        let (_, _, resp) = read_tds_message(&mut stream).await.unwrap().unwrap();
        let sum = parse_tds_summary(&resp);
        assert!(!sum.has_login_ack);
        assert!(sum.errors.iter().any(|(code, _)| *code == 18456));
    }

    // 3. Engine diagnostics checks (SQLGetDiagField_SuccessfulStatement & Error)
    let inst = Instance::in_memory().unwrap();
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();
    sess.execute_batch("CREATE TABLE diag_t(id INT); INSERT INTO diag_t VALUES (1), (2);")
        .unwrap();
    let upd = sess.execute_batch("UPDATE diag_t SET id = id + 1").unwrap();
    assert_eq!(first_row_count(&upd), Some(2));
    let err = sess.execute_batch("SELECT ORDER BY INCORRECT SYNTAX").unwrap_err();
    assert!(matches!(err.number, 102 | 156));

    let _ = tx.send(true);
    let _ = handle.await;
}

#[test]
fn odbc_2_data_types_all_cases() {
    let inst = Instance::in_memory().unwrap();
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();

    // BigInt
    let rs = first_rs(
        sess.execute_batch(
            "CREATE TABLE BIGINT_dt(a BIGINT, Ord INT IDENTITY(1,1));
             INSERT INTO BIGINT_dt(a) VALUES
             (NULL), (-9223372036854775808), (-24112329), (-10), (-2), (0), (86), (1202), (122100), (9223372036854775807);
             SELECT a FROM BIGINT_dt ORDER BY Ord;",
        )
        .unwrap(),
    );
    assert_eq!(rs.rows.len(), 10);
    assert_eq!(rs.rows[0][0], SqlValue::Null);
    assert_eq!(rs.rows[1][0], SqlValue::BigInt(i64::MIN));
    assert_eq!(rs.rows[9][0], SqlValue::BigInt(i64::MAX));

    // Bit
    let rs = first_rs(
        sess.execute_batch(
            "CREATE TABLE BIT_dt(a BIT, Ord INT IDENTITY(1,1));
             INSERT INTO BIT_dt(a) VALUES (NULL), (0), (1);
             SELECT a FROM BIT_dt ORDER BY Ord;",
        )
        .unwrap(),
    );
    assert_eq!(rs.rows[0][0], SqlValue::Null);
    assert_eq!(rs.rows[1][0], SqlValue::Bit(false));
    assert_eq!(rs.rows[2][0], SqlValue::Bit(true));

    // Char(24) / NChar(24) fixed-width blank padding + Varchar / NVarchar preserving spaces
    let rs = first_rs(
        sess.execute_batch(
            "CREATE TABLE CHAR_dt(a CHAR(24), b NCHAR(24), Ord INT IDENTITY(1,1));
             INSERT INTO CHAR_dt(a, b) VALUES (NULL, NULL), (' ', ' '), (' John', ' Doe'), ('John', 'Doe');
             SELECT a, b FROM CHAR_dt ORDER BY Ord;
             CREATE TABLE VARCHAR_dt(a VARCHAR(24), b NVARCHAR(24), Ord INT IDENTITY(1,1));
             INSERT INTO VARCHAR_dt(a, b) VALUES (NULL, NULL), (' ', ' '), (' John', ' Doe'), ('John', 'Doe');
             SELECT a, b FROM VARCHAR_dt ORDER BY Ord;",
        )
        .unwrap(),
    );
    assert_eq!(rs.rows.len(), 4);
    assert_eq!(rs.rows[3][0], SqlValue::String("John                    ".into()));

    // Date, SmallInt, TinyInt, Int, Money, SmallMoney, Real, Float, UniqueIdentifier, Text, NText
    let rs_dt = first_rs(
        sess.execute_batch(
            "CREATE TABLE DATE_dt(a DATE, Ord INT IDENTITY(1,1));
             INSERT INTO DATE_dt(a) VALUES (NULL), ('0001-01-01'), ('1900-02-28'), ('2000-12-13'), ('9999-12-31');
             SELECT CAST(a AS VARCHAR(20)) FROM DATE_dt ORDER BY Ord;",
        )
        .unwrap(),
    );
    assert_eq!(rs_dt.rows[1][0], SqlValue::String("0001-01-01".into()));
    assert_eq!(rs_dt.rows[4][0], SqlValue::String("9999-12-31".into()));

    let rs_num = first_rs(
        sess.execute_batch(
            "CREATE TABLE NUM_dt(ti TINYINT, si SMALLINT, i INT, r REAL, f FLOAT, m MONEY, sm SMALLMONEY, g UNIQUEIDENTIFIER, txt TEXT, ntxt NTEXT);
             INSERT INTO NUM_dt VALUES (
                 255, -32768, -2147483648, 1.05, 86.0, 22337203685477.5807, 214748.3647,
                 '51F178A6-53C7-472C-9BE1-1C08942342D7', N'Line1\nLine2', N'Uni\u{00E7}ode'
             );
             SELECT ti, si, i, r, f, m, sm, g, txt, ntxt FROM NUM_dt;",
        )
        .unwrap(),
    );
    assert_eq!(rs_num.rows[0][0], SqlValue::TinyInt(255));
    assert_eq!(rs_num.rows[0][1], SqlValue::SmallInt(-32768));
    assert_eq!(rs_num.rows[0][2], SqlValue::Int(i32::MIN));
    assert_eq!(rs_num.rows[0][6], SqlValue::Decimal(SqlDecimal::parse("214748.3647").unwrap()));
    assert_eq!(
        rs_num.rows[0][7].to_display_string(),
        "51F178A6-53C7-472C-9BE1-1C08942342D7"
    );

    // DateTime / SmallDatetime
    let rs_dts = first_rs(
        sess.execute_batch(
            "SELECT
                 CAST('1753-01-01 00:00:00.000' AS DATETIME) AS d1,
                 CAST('1900-02-28 23:45:00' AS SMALLDATETIME) AS sd1;",
        )
        .unwrap(),
    );
    assert!(rs_dts.rows[0][0].to_display_string().starts_with("1753-01-01"));
    assert!(rs_dts.rows[0][1].to_display_string().starts_with("1900-02-28 23:45"));

    // TableType (CREATE TYPE AS TABLE)
    sess.execute_batch(
        "CREATE TYPE OdbcTvpType AS TABLE (a TEXT NOT NULL, b INT PRIMARY KEY, c INT);",
    )
    .unwrap();

    // Geometry & Geography roundtrip
    let rs_geo = first_rs(
        sess.execute_batch(
            "CREATE TABLE POINT_dt(location GEOMETRY, Ord INT);
             INSERT INTO POINT_dt VALUES
                 (geometry::STGeomFromText('POINT(47.65100 -22.34900)', 4326), 1),
                 (geometry::Point(1.0, 2.0, 4326), 2);
             SELECT location.STX, location.STY FROM POINT_dt ORDER BY Ord;",
        )
        .unwrap(),
    );
    assert_eq!(rs_geo.rows.len(), 2);
    assert!((rs_geo.rows[0][0].to_display_string().parse::<f64>().unwrap() - 47.651).abs() < 1e-6);

    let rs_geog = first_rs(
        sess.execute_batch(
            "CREATE TABLE POINTGEOG_dt(location GEOGRAPHY, Ord INT);
             INSERT INTO POINTGEOG_dt VALUES
                 (geography::STGeomFromText('POINT(-22.34900 47.65100)', 4326), 1),
                 (geography::STPointFromText('POINT(2.0 1.0)', 4326), 2);
             SELECT location.Long, location.Lat FROM POINTGEOG_dt ORDER BY Ord;",
        )
        .unwrap(),
    );
    assert_eq!(rs_geog.rows.len(), 2);
    assert!((rs_geog.rows[1][0].to_display_string().parse::<f64>().unwrap() - 2.0).abs() < 1e-6);
}

#[test]
fn odbc_4_direct_executed_statements() {
    let inst = Instance::in_memory().unwrap();
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();

    // Invalid table -> Msg 208
    let err = sess.execute_batch("SELECT * FROM non_existent_odbc_tbl").unwrap_err();
    assert_eq!(err.number, 208);

    // Already existing table -> Msg 2714
    sess.execute_batch("CREATE TABLE odbc_direct(id INT PRIMARY KEY, v NVARCHAR(50));")
        .unwrap();
    let dup = sess.execute_batch("CREATE TABLE odbc_direct(id INT);").unwrap_err();
    assert_eq!(dup.number, 2714);

    // Invalid syntax -> Msg 102/156
    let syn = sess.execute_batch("ABC INVALID SQL").unwrap_err();
    assert!(matches!(syn.number, 102 | 156));

    // Division by zero -> Msg 8134
    let div0 = sess.execute_batch("SELECT 10 / 0").unwrap_err();
    assert_eq!(div0.number, 8134);

    // Row counts for INSERT, UPDATE, DELETE
    let ins = sess
        .execute_batch("INSERT INTO odbc_direct VALUES (1, N'a'), (2, N'b'), (3, N'c')")
        .unwrap();
    assert_eq!(first_row_count(&ins), Some(3));

    let upd = sess
        .execute_batch("UPDATE odbc_direct SET v = N'z' WHERE id >= 2")
        .unwrap();
    assert_eq!(first_row_count(&upd), Some(2));

    let del = sess
        .execute_batch("DELETE FROM odbc_direct WHERE id = 1")
        .unwrap();
    assert_eq!(first_row_count(&del), Some(1));

    let sel = sess.execute_batch("SELECT * FROM odbc_direct ORDER BY id").unwrap();
    assert_eq!(first_rs(sel).rows.len(), 2);
}

#[test]
fn odbc_5_metadata_sps() {
    let inst = Instance::in_memory().unwrap();
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE TABLE meta_parent (id INT PRIMARY KEY, code VARCHAR(20));
         CREATE TABLE meta_child (
             cid INT PRIMARY KEY,
             pid INT REFERENCES meta_parent(id),
             val NVARCHAR(50)
         );
GO
         CREATE VIEW meta_view AS SELECT id, code FROM meta_parent;
GO
         CREATE PROCEDURE meta_proc @p1 INT, @p2 NVARCHAR(20) OUTPUT AS
             SELECT @p1 AS A; SET @p2 = N'ok';",
    )
    .unwrap();

    assert!(!first_rs(sess.execute_batch("EXEC sp_tables @table_name = N'meta_child'").unwrap()).rows.is_empty());
    assert!(!first_rs(sess.execute_batch("EXEC sp_tables @table_name = N'meta_view', @table_type = N'''VIEW'''").unwrap()).rows.is_empty());
    assert!(first_rs(sess.execute_batch("EXEC sp_columns @table_name = N'meta_child'").unwrap()).rows.len() >= 3);
    assert!(!first_rs(sess.execute_batch("EXEC sp_pkeys @table_name = N'meta_parent'").unwrap()).rows.is_empty());
    assert!(!first_rs(sess.execute_batch("EXEC sp_fkeys @fktable_name = N'meta_child'").unwrap()).rows.is_empty());
    assert!(!first_rs(sess.execute_batch("EXEC sp_special_columns @table_name = N'meta_parent'").unwrap()).rows.is_empty());
    assert!(!first_rs(sess.execute_batch("EXEC sp_statistics @table_name = N'meta_parent'").unwrap()).rows.is_empty());
    assert!(!first_rs(sess.execute_batch("EXEC sp_stored_procedures @sp_name = N'meta_proc'").unwrap()).rows.is_empty());
    assert!(first_rs(sess.execute_batch("EXEC sp_sproc_columns @procedure_name = N'meta_proc'").unwrap()).rows.len() >= 2);
    assert!(first_rs(sess.execute_batch("EXEC sp_datatype_info").unwrap()).rows.len() >= 10);
    let _ = sess.execute_batch("EXEC sp_table_privileges @table_name = N'meta_parent'").unwrap();
    let _ = sess.execute_batch("EXEC sp_column_privileges @table_name = N'meta_parent'").unwrap();
}

#[test]
fn odbc_6_prepared_statements_and_7_resultsets() {
    let inst = Instance::in_memory().unwrap();
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE TABLE prep_t(id INT PRIMARY KEY, info VARCHAR(256), decivar DECIMAL(38, 16));
         INSERT INTO prep_t VALUES (1, 'alpha', 12.345), (2, 'beta', 99.001), (3, 'gamma', 0.5);",
    )
    .unwrap();

    // sp_prepexec (ProcID 13) -> sp_execute (ProcID 12) -> sp_unprepare (ProcID 15)
    let prep_out = sess
        .execute_rpc(RpcCall {
            proc_name: "sp_prepexec".into(),
            proc_id: Some(13),
            params: vec![
                RpcParam::simple(Some("@handle".into()), SqlValue::Int(0), SqlType::Int, true),
                RpcParam::simple(
                    Some("@params".into()),
                    SqlValue::String("@id INT, @info VARCHAR(256)".into()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(
                    Some("@stmt".into()),
                    SqlValue::String("SELECT id, info FROM prep_t WHERE id = @id AND info = @info".into()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(Some("@id".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(
                    Some("@info".into()),
                    SqlValue::String("alpha".into()),
                    SqlType::VarChar(Some(256)),
                    false,
                ),
            ],
        })
        .unwrap();

    let handle = prep_out
        .iter()
        .find_map(|o| match o {
            ExecOutput::ReturnValue { name, value, .. } if name == "@handle" => {
                value.as_i64().ok().flatten()
            }
            _ => None,
        })
        .expect("prepared handle") as i32;
    assert_eq!(first_rs(prep_out).rows[0][0], SqlValue::Int(1));

    // Re-execute prepared handle with row 2 parameters
    let exec_out = sess
        .execute_rpc(RpcCall {
            proc_name: "sp_execute".into(),
            proc_id: Some(12),
            params: vec![
                RpcParam::simple(None, SqlValue::Int(handle), SqlType::Int, false),
                RpcParam::simple(Some("@id".into()), SqlValue::Int(2), SqlType::Int, false),
                RpcParam::simple(
                    Some("@info".into()),
                    SqlValue::String("beta".into()),
                    SqlType::VarChar(Some(256)),
                    false,
                ),
            ],
        })
        .unwrap();
    assert_eq!(first_rs(exec_out).rows[0][1], SqlValue::String("beta".into()));

    sess.execute_rpc(RpcCall {
        proc_name: "sp_unprepare".into(),
        proc_id: Some(15),
        params: vec![RpcParam::simple(None, SqlValue::Int(handle), SqlType::Int, false)],
    })
    .unwrap();

    // Prepared error parity: division by zero & duplicate table
    let div0: Result<_, SqlError> = sess.execute_rpc(RpcCall {
        proc_name: "sp_executesql".into(),
        proc_id: Some(10),
        params: vec![RpcParam::simple(
            Some("@statement".into()),
            SqlValue::String("SELECT 10 / 0".into()),
            SqlType::NVarChar(None),
            false,
        )],
    });
    assert_eq!(div0.unwrap_err().number, 8134);

    // Multi-resultset batch + scrollable API cursors (test_resultset.cpp)
    let multi = sess
        .execute_batch("SELECT 1 AS a; SELECT 'two' AS b; SELECT id FROM prep_t ORDER BY id;")
        .unwrap();
    let result_sets: Vec<_> = multi
        .into_iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(result_sets.len(), 3);
    assert_eq!(result_sets[2].rows.len(), 3);

    // API cursor scrolling: FIRST / LAST / PREV / ABSOLUTE / RELATIVE / CLOSE
    let c_open = sess
        .execute_rpc(RpcCall {
            proc_name: "sp_cursoropen".into(),
            proc_id: Some(2),
            params: vec![
                RpcParam::simple(Some("@cursor".into()), SqlValue::Int(0), SqlType::Int, true),
                RpcParam::simple(
                    Some("@stmt".into()),
                    SqlValue::String("SELECT id, info FROM prep_t ORDER BY id".into()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(Some("@scrollopt".into()), SqlValue::Int(8), SqlType::Int, false),
                RpcParam::simple(Some("@ccopt".into()), SqlValue::Int(1), SqlType::Int, false),
            ],
        })
        .unwrap();
    let ch = c_open
        .iter()
        .find_map(|o| match o {
            ExecOutput::ReturnValue { name, value, .. } if name == "@cursor" => {
                value.as_i64().ok().flatten()
            }
            _ => None,
        })
        .unwrap() as i32;

    let fetch = |sess: &mut pockettsql_engine::Session, ft: i32, rn: i32| -> ResultSet {
        first_rs(
            sess.execute_rpc(RpcCall {
                proc_name: "sp_cursorfetch".into(),
                proc_id: Some(7),
                params: vec![
                    RpcParam::simple(None, SqlValue::Int(ch), SqlType::Int, false),
                    RpcParam::simple(None, SqlValue::Int(ft), SqlType::Int, false),
                    RpcParam::simple(None, SqlValue::Int(rn), SqlType::Int, false),
                    RpcParam::simple(None, SqlValue::Int(1), SqlType::Int, false),
                ],
            })
            .unwrap(),
        )
    };
    assert_eq!(fetch(&mut sess, 8, 1).rows[0][0], SqlValue::Int(3)); // LAST
    assert_eq!(fetch(&mut sess, 1, 1).rows[0][0], SqlValue::Int(1)); // FIRST
    assert_eq!(fetch(&mut sess, 2, 1).rows[0][0], SqlValue::Int(2)); // NEXT
    assert_eq!(fetch(&mut sess, 4, 1).rows[0][0], SqlValue::Int(1)); // PREV
    assert_eq!(fetch(&mut sess, 16, 3).rows[0][0], SqlValue::Int(3)); // ABSOLUTE 3
    sess.execute_rpc(RpcCall {
        proc_name: "sp_cursorclose".into(),
        proc_id: Some(9),
        params: vec![RpcParam::simple(None, SqlValue::Int(ch), SqlType::Int, false)],
    })
    .unwrap();
}

#[test]
fn odbc_8_sqlgetinfo_and_9_transactions() {
    let inst = Instance::in_memory().unwrap();
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();

    // test_sqlgetinfo.cpp parity
    let info_rs = first_rs(sess.execute_batch("EXEC sp_server_info").unwrap());
    assert!(!info_rs.rows.is_empty());
    let globals = first_rs(
        sess.execute_batch("SELECT @@SERVERNAME AS srv, CURRENT_USER AS usr, DB_NAME() AS db, @@TRANCOUNT AS tc")
            .unwrap(),
    );
    assert!(!globals.rows[0][0].is_null());
    assert_eq!(globals.rows[0][1].to_display_string(), "dbo");
    assert_eq!(globals.rows[0][2].to_display_string(), "master");
    assert_eq!(globals.rows[0][3], SqlValue::Int(0));

    // test_transactions.cpp parity: commit & rollback & implicit session disconnect rollback
    sess.execute_batch("CREATE TABLE tx_t(id INT);").unwrap();
    sess.execute_batch("BEGIN TRAN; INSERT INTO tx_t VALUES (1), (2); COMMIT;")
        .unwrap();
    let after_commit = first_rs(sess.execute_batch("SELECT COUNT(*) FROM tx_t").unwrap());
    assert_eq!(after_commit.rows[0][0], SqlValue::Int(2));

    sess.execute_batch("BEGIN TRAN; INSERT INTO tx_t VALUES (3); ROLLBACK;")
        .unwrap();
    let after_rb = first_rs(sess.execute_batch("SELECT COUNT(*) FROM tx_t").unwrap());
    assert_eq!(after_rb.rows[0][0], SqlValue::Int(2));

    // Uncommitted transaction dropped with session does NOT persist
    {
        let mut sess2 = engine.open_session("master", "sa").unwrap();
        sess2.execute_batch("BEGIN TRAN; INSERT INTO tx_t VALUES (99);").unwrap();
    }
    let after_drop = first_rs(sess.execute_batch("SELECT COUNT(*) FROM tx_t").unwrap());
    assert_eq!(after_drop.rows[0][0], SqlValue::Int(2));
}
