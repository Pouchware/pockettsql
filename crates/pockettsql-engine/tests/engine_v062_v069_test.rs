use pockettsql_catalog::Instance;
use pockettsql_engine::*;
use pockettsql_types::{ExecOutput, SqlValue};

#[test]
fn v062_babelfish_builtin_functions() {
    let inst = Instance::in_memory().unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
        outs.into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .expect("expected ResultSet")
    };

    // 1. ERROR_PROCEDURE() top-level NULL vs stored procedure catch
    sess.execute_batch(
        "CREATE PROCEDURE dbo.usp_FailInnerV062 AS
         BEGIN
            RAISERROR('boom', 16, 1);
         END;",
    )
    .unwrap();
    let rs_ep = caught_result(
        sess.execute_batch(
            "DECLARE @top NVARCHAR(128), @inner NVARCHAR(128);
             BEGIN TRY SELECT 1/0; END TRY BEGIN CATCH SET @top = ERROR_PROCEDURE(); END CATCH;
             BEGIN TRY EXEC dbo.usp_FailInnerV062; END TRY BEGIN CATCH SET @inner = ERROR_PROCEDURE(); END CATCH;
             SELECT @top, @inner;",
        )
        .unwrap(),
    );
    assert_eq!(rs_ep.rows[0][0], SqlValue::Null);
    assert_eq!(rs_ep.rows[0][1], SqlValue::String("dbo.usp_FailInnerV062".into()));

    // 2. IDENT_SEED / IDENT_INCR & TRIGGER_NESTLEVEL
    sess.execute_batch(
        "CREATE TABLE dbo.TIdV062 (id INT IDENTITY(100, 5) PRIMARY KEY, name VARCHAR(20));
         CREATE TABLE dbo.TLogV062 (nl INT, nl_after INT, nl_io INT, host VARCHAR(50));
GO
         CREATE TRIGGER dbo.tr_v062 ON dbo.TIdV062 AFTER INSERT AS
         BEGIN
            INSERT INTO dbo.TLogV062
            SELECT TRIGGER_NESTLEVEL(),
                   TRIGGER_NESTLEVEL(OBJECT_ID('dbo.tr_v062'), 'AFTER', 'DML'),
                   TRIGGER_NESTLEVEL(OBJECT_ID('dbo.tr_v062'), 'INSTEAD OF', 'DML'),
                   HOST_ID();
         END;
         INSERT INTO dbo.TIdV062(name) VALUES ('Abc');",
    )
    .unwrap();
    let rs_trig = first_rs(
        sess.execute_batch(
            "SELECT nl, nl_after, nl_io, LEN(host),
                    TRIGGER_NESTLEVEL(),
                    IDENT_SEED('dbo.TIdV062'),
                    IDENT_INCR('dbo.TIdV062')
             FROM dbo.TLogV062;",
        )
        .unwrap(),
    );
    assert_eq!(rs_trig.rows[0][0], SqlValue::Int(1));
    assert_eq!(rs_trig.rows[0][1], SqlValue::Int(1));
    assert_eq!(rs_trig.rows[0][2], SqlValue::Int(0));
    assert!(matches!(rs_trig.rows[0][3], SqlValue::Int(n) if n > 0));
    assert_eq!(rs_trig.rows[0][4], SqlValue::Int(0));
    assert_eq!(rs_trig.rows[0][5].to_display_string(), "100");
    assert_eq!(rs_trig.rows[0][6].to_display_string(), "5");

    // 3. STRING_ESCAPE, BINARY_CHECKSUM(*), fn_varbintohexstr/substring, ENCRYPT/DECRYPTBYPASSPHRASE, *PROPERTY
    let rs_fn = first_rs(
        sess.execute_batch(
            "DECLARE @enc VARBINARY(8000) = ENCRYPTBYPASSPHRASE('secret!', 'hello world', 1, 'auth1');
             SELECT
                STRING_ESCAPE('a\"b\\c\nd', 'json'),
                NULL,
                CASE WHEN BINARY_CHECKSUM('Abc') <> BINARY_CHECKSUM('abc') THEN 1 ELSE 0 END,
                CASE WHEN CHECKSUM('Abc') = CHECKSUM('abc') THEN 1 ELSE 0 END,
                (SELECT BINARY_CHECKSUM(*) FROM dbo.TIdV062),
                sys.fn_varbintohexstr(0xDEAD01),
                sys.fn_varbintohexsubstring(0, 0xDEAD01, 2, 2),
                CONVERT(VARCHAR(100), DECRYPTBYPASSPHRASE('secret!', @enc, 1, 'auth1')),
                DECRYPTBYPASSPHRASE('wrong!', @enc, 1, 'auth1'),
                DECRYPTBYPASSPHRASE('secret!', @enc, 1, 'wrong_auth'),
                COLLATIONPROPERTY('SQL_Latin1_General_CP1_CI_AS', 'CodePage'),
                COLLATIONPROPERTY('SQL_Latin1_General_CP1_CI_AS', 'LCID'),
                TYPEPROPERTY('decimal', 'Precision'),
                LOGINPROPERTY('sa', 'IsLocked'),
                LOGINPROPERTY('nonexistent_login_xyz', 'IsLocked'),
                ASSEMBLYPROPERTY('MyAsm', 'SimpleName');",
        )
        .unwrap(),
    );
    // SQL Server 2022 knows only the type json.
    assert_eq!(sess.execute_batch("SELECT STRING_ESCAPE('x', 'xml')").unwrap_err().number, 13622);
    assert_eq!(rs_fn.rows[0][0], SqlValue::String("a\\\"b\\\\c\\nd".into()));
    assert_eq!(rs_fn.rows[0][1], SqlValue::Null);
    assert_eq!(rs_fn.rows[0][2], SqlValue::Int(1));
    assert_eq!(rs_fn.rows[0][3], SqlValue::Int(1));
    assert!(matches!(rs_fn.rows[0][4], SqlValue::Int(_)));
    assert_eq!(rs_fn.rows[0][5], SqlValue::String("0xdead01".into()));
    assert_eq!(rs_fn.rows[0][6], SqlValue::String("ad01".into()));
    assert_eq!(rs_fn.rows[0][7], SqlValue::String("hello world".into()));
    assert_eq!(rs_fn.rows[0][8], SqlValue::Null);
    assert_eq!(rs_fn.rows[0][9], SqlValue::Null);
    assert_eq!(rs_fn.rows[0][10], SqlValue::Variant { base_type: Box::new(pockettsql_types::SqlType::Int), value: Box::new(SqlValue::Int(1252)) });
    assert_eq!(rs_fn.rows[0][11], SqlValue::Variant { base_type: Box::new(pockettsql_types::SqlType::Int), value: Box::new(SqlValue::Int(1033)) });
    assert_eq!(rs_fn.rows[0][12], SqlValue::Int(38));
    assert_eq!(rs_fn.rows[0][13], SqlValue::Int(0));
    assert_eq!(rs_fn.rows[0][14], SqlValue::Null);
    assert_eq!(rs_fn.rows[0][15], SqlValue::Null);
}

#[test]
fn v063_odbc_catalog_sps_and_api_cursors() {
    use pockettsql_types::SqlType;
    let inst = Instance::in_memory().unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    let first_rs = |outs: Vec<ExecOutput>| -> pockettsql_types::ResultSet {
        outs.into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .expect("expected ResultSet")
    };

    sess.execute_batch(
        "CREATE TABLE dbo.ItemsV063 (id INT PRIMARY KEY, name VARCHAR(50));
         CREATE INDEX IX_ItemsV063_Name ON dbo.ItemsV063(name);
         INSERT INTO dbo.ItemsV063 VALUES (1, 'alpha'), (2, 'beta');
GO
         CREATE PROCEDURE dbo.usp_EchoV063 @p1 INT, @p2 VARCHAR(20) OUTPUT AS
         BEGIN SET @p2 = 'ok'; RETURN @p1; END;",
    )
    .unwrap();

    // 1. ODBC / JDBC / SSMS catalog SPs
    let rs_dt = first_rs(sess.execute_batch("EXEC sp_datatype_info;").unwrap());
    assert!(rs_dt.rows.len() >= 20);
    assert_eq!(rs_dt.columns[0].name, "TYPE_NAME");
    let rs_dt_int = first_rs(sess.execute_batch("EXEC sp_datatype_info @data_type = 4;").unwrap());
    assert!(rs_dt_int.rows.iter().any(|r| r[0] == SqlValue::String("int".into())));

    let rs_si = first_rs(sess.execute_batch("EXEC sp_server_info;").unwrap());
    assert!(rs_si.rows.iter().any(|r| r[1] == SqlValue::String("DBMS_NAME".into())));

    let rs_stat = first_rs(sess.execute_batch("EXEC sp_statistics @table_name = N'ItemsV063';").unwrap());
    assert!(rs_stat.rows.len() >= 3); // table stat row + PK + IX_ItemsV063_Name
    assert!(rs_stat.rows.iter().any(|r| r[5] == SqlValue::String("IX_ItemsV063_Name".into())));

    let rs_sc = first_rs(sess.execute_batch("EXEC sp_special_columns @table_name = N'ItemsV063';").unwrap());
    assert_eq!(rs_sc.rows.len(), 1);
    assert_eq!(rs_sc.rows[0][1], SqlValue::String("id".into()));

    let rs_sps = first_rs(sess.execute_batch("EXEC sp_stored_procedures @sp_name = N'usp_EchoV063';").unwrap());
    assert_eq!(rs_sps.rows.len(), 1);

    let rs_spcols = first_rs(sess.execute_batch("EXEC sp_sproc_columns @procedure_name = N'usp_EchoV063';").unwrap());
    assert_eq!(rs_spcols.rows.len(), 3); // @RETURN_VALUE, @p1, @p2

    let rs_lock = first_rs(sess.execute_batch("EXEC sp_lock;").unwrap());
    assert_eq!(rs_lock.columns[0].name, "spid");

    // 2. sp_reset_connection resets SET options & session context
    sess.execute_batch(
        "SET DATEFIRST 1; SET ANSI_NULLS OFF; EXEC sp_set_session_context N'k', N'v';",
    )
    .unwrap();
    sess.execute_rpc(RpcCall {
        proc_name: "sp_reset_connection".into(),
        proc_id: None,
        params: vec![],
    })
    .unwrap();
    let rs_reset = first_rs(
        sess.execute_batch("SELECT @@DATEFIRST, SESSION_CONTEXT(N'k'), @@OPTIONS;")
            .unwrap(),
    );
    assert_eq!(rs_reset.rows[0][0], SqlValue::TinyInt(7));
    assert_eq!(rs_reset.rows[0][1], SqlValue::Null);
    assert_eq!(rs_reset.rows[0][2], SqlValue::Int(5432));

    // 3. Full API Cursor RPCs: sp_cursorprepare -> sp_cursorexecute -> sp_cursorfetch -> sp_cursor_list -> sp_describe_cursor -> sp_cursor (UPDATE/DELETE/INSERT/REFRESH) -> close -> unprepare
    let out_prep = sess
        .execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(3), // sp_cursorprepare
            params: vec![
                RpcParam::simple(Some("@prepared_handle".into()), SqlValue::Null, SqlType::Int, true),
                RpcParam::simple(Some("@params".into()), SqlValue::Null, SqlType::NVarChar(None), false),
                RpcParam::simple(
                    Some("@stmt".into()),
                    SqlValue::String("SELECT id, name FROM dbo.ItemsV063 ORDER BY id".into()),
                    SqlType::NVarChar(None),
                    false,
                ),
            ],
        })
        .unwrap();
    let prep_handle = out_prep
        .into_iter()
        .find_map(|o| match o {
            ExecOutput::ReturnValue { name, value, .. } if name == "@prepared_handle" => {
                value.as_i64().ok().flatten()
            }
            _ => None,
        })
        .unwrap() as i32;

    let out_exec = sess
        .execute_rpc(RpcCall {
            proc_name: String::new(),
            proc_id: Some(4), // sp_cursorexecute
            params: vec![
                RpcParam::simple(
                    Some("@prepared_handle".into()),
                    SqlValue::Int(prep_handle),
                    SqlType::Int,
                    false,
                ),
                RpcParam::simple(Some("@cursor".into()), SqlValue::Null, SqlType::Int, true),
                RpcParam::simple(Some("@scrollopt".into()), SqlValue::Int(1), SqlType::Int, false),
                RpcParam::simple(Some("@ccopt".into()), SqlValue::Int(4), SqlType::Int, false),
                RpcParam::simple(Some("@rowcount".into()), SqlValue::Null, SqlType::Int, true),
            ],
        })
        .unwrap();
    let cursor_handle = out_exec
        .iter()
        .find_map(|o| match o {
            ExecOutput::ReturnValue { name, value, .. } if name == "@cursor" => {
                value.as_i64().ok().flatten()
            }
            _ => None,
        })
        .unwrap() as i32;
    assert!(
        out_exec.iter().any(|o| matches!(
            o,
            ExecOutput::ReturnValue { name, value: SqlValue::Int(2), .. } if name == "@rowcount"
        ))
    );

    let rs_cl = first_rs(
        sess.execute_rpc(RpcCall {
            proc_name: "sp_cursor_list".into(),
            proc_id: None,
            params: vec![],
        })
        .unwrap(),
    );
    assert_eq!(rs_cl.rows.len(), 1);

    let rs_dc = first_rs(
        sess.execute_rpc(RpcCall {
            proc_name: "sp_describe_cursor".into(),
            proc_id: None,
            params: vec![
                RpcParam::simple(None, SqlValue::Null, SqlType::Int, true),
                RpcParam::simple(
                    Some("@cursor_source".into()),
                    SqlValue::String(cursor_handle.to_string()),
                    SqlType::NVarChar(None),
                    false,
                ),
            ],
        })
        .unwrap(),
    );
    assert_eq!(rs_dc.rows[0][3], SqlValue::Int(2));

    // Positioned UPDATE on row 1
    sess.execute_rpc(RpcCall {
        proc_name: String::new(),
        proc_id: Some(1), // sp_cursor
        params: vec![
            RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cursor_handle), SqlType::Int, false),
            RpcParam::simple(Some("@optype".into()), SqlValue::Int(1), SqlType::Int, false),
            RpcParam::simple(Some("@rownum".into()), SqlValue::Int(1), SqlType::Int, false),
            RpcParam::simple(Some("@table".into()), SqlValue::Null, SqlType::NVarChar(None), false),
            RpcParam::simple(Some("@name".into()), SqlValue::String("alpha_upd".into()), SqlType::VarChar(Some(50)), false),
        ],
    })
    .unwrap();
    // Positioned DELETE on row 2
    sess.execute_rpc(RpcCall {
        proc_name: String::new(),
        proc_id: Some(1),
        params: vec![
            RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cursor_handle), SqlType::Int, false),
            RpcParam::simple(Some("@optype".into()), SqlValue::Int(2), SqlType::Int, false),
            RpcParam::simple(Some("@rownum".into()), SqlValue::Int(2), SqlType::Int, false),
            RpcParam::simple(Some("@table".into()), SqlValue::Null, SqlType::NVarChar(None), false),
        ],
    })
    .unwrap();
    // Positioned INSERT
    sess.execute_rpc(RpcCall {
        proc_name: String::new(),
        proc_id: Some(1),
        params: vec![
            RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cursor_handle), SqlType::Int, false),
            RpcParam::simple(Some("@optype".into()), SqlValue::Int(4), SqlType::Int, false),
            RpcParam::simple(Some("@rownum".into()), SqlValue::Int(1), SqlType::Int, false),
            RpcParam::simple(Some("@table".into()), SqlValue::Null, SqlType::NVarChar(None), false),
            RpcParam::simple(Some("@id".into()), SqlValue::Int(3), SqlType::Int, false),
            RpcParam::simple(Some("@name".into()), SqlValue::String("gamma".into()), SqlType::VarChar(Some(50)), false),
        ],
    })
    .unwrap();

    let rs_after = first_rs(
        sess.execute_batch("SELECT id, name FROM dbo.ItemsV063 ORDER BY id;")
            .unwrap(),
    );
    assert_eq!(rs_after.rows.len(), 2);
    assert_eq!(rs_after.rows[0], vec![SqlValue::Int(1), SqlValue::String("alpha_upd".into())]);
    assert_eq!(rs_after.rows[1], vec![SqlValue::Int(3), SqlValue::String("gamma".into())]);

    // Close & unprepare
    sess.execute_rpc(RpcCall {
        proc_name: String::new(),
        proc_id: Some(9),
        params: vec![RpcParam::simple(Some("@cursor".into()), SqlValue::Int(cursor_handle), SqlType::Int, false)],
    })
    .unwrap();
    sess.execute_rpc(RpcCall {
        proc_name: String::new(),
        proc_id: Some(6),
        params: vec![RpcParam::simple(Some("@prepared_handle".into()), SqlValue::Int(prep_handle), SqlType::Int, false)],
    })
    .unwrap();
}

#[test]
fn v064_constraints_openquery_partitioning_roles() {
    use std::sync::Arc;
    use pockettsql_catalog::{LinkedServerClient, LinkedServerConfig};
    use pockettsql_types::{ColumnMeta, ResultSet, SqlError, SqlType};

    struct MockRemote;
    impl LinkedServerClient for MockRemote {
        fn execute_query(&self, _cfg: &LinkedServerConfig, sql: &str) -> Result<ResultSet, SqlError> {
            Ok(ResultSet {
                columns: vec![
                    ColumnMeta::new("k", SqlType::Int, false, false),
                    ColumnMeta::new("sql_txt", SqlType::NVarChar(Some(100)), false, false),
                ],
                rows: vec![vec![SqlValue::Int(42), SqlValue::String(sql.to_string())]],
            })
        }
    }

    let inst = Instance::in_memory().unwrap();
    inst.set_linked_server_client(Some(Arc::new(MockRemote)));
    let eng = Engine::new(inst.clone());
    let mut sess = eng.open_session("master", "sa").unwrap();

    let first_rs = |outs: Vec<ExecOutput>| -> ResultSet {
        outs.into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r),
                _ => None,
            })
            .expect("expected ResultSet")
    };

    // 1. ALTER TABLE NOCHECK / CHECK / WITH CHECK CHECK CONSTRAINT + Msg 547
    sess.execute_batch(
        "CREATE TABLE dbo.ParentV064 (pid INT PRIMARY KEY);
         INSERT INTO dbo.ParentV064 VALUES (1);
         CREATE TABLE dbo.OrdV064 (
            id INT PRIMARY KEY,
            pid INT NULL,
            amt INT NOT NULL,
            CONSTRAINT CK_Pos CHECK (amt > 0),
            CONSTRAINT FK_Ord_Parent FOREIGN KEY (pid) REFERENCES dbo.ParentV064(pid)
         );
         INSERT INTO dbo.OrdV064 VALUES (1, 1, 10);",
    )
    .unwrap();

    // Disable CHECK & FK via NOCHECK
    sess.execute_batch(
        "ALTER TABLE dbo.OrdV064 NOCHECK CONSTRAINT CK_Pos;
         ALTER TABLE dbo.OrdV064 NOCHECK CONSTRAINT FK_Ord_Parent;
         INSERT INTO dbo.OrdV064 VALUES (2, 999, -5);",
    )
    .unwrap();

    // WITH CHECK CHECK fails with Msg 547 on existing bad row
    let err_ck = sess
        .execute_batch("ALTER TABLE dbo.OrdV064 WITH CHECK CHECK CONSTRAINT CK_Pos;")
        .unwrap_err();
    assert_eq!(err_ck.number, 547);

    // WITH NOCHECK CHECK re-enables for future rows without validating old rows, marks is_not_trusted=1
    sess.execute_batch("ALTER TABLE dbo.OrdV064 WITH NOCHECK CHECK CONSTRAINT CK_Pos;")
        .unwrap();
    let err_new = sess
        .execute_batch("INSERT INTO dbo.OrdV064 VALUES (3, NULL, -1);")
        .unwrap_err();
    assert_eq!(err_new.number, 547);

    let rs_untrust = first_rs(
        sess.execute_batch(
            "SELECT is_disabled, is_not_trusted FROM sys.check_constraints WHERE name = N'CK_Pos';",
        )
        .unwrap(),
    );
    assert_eq!(rs_untrust.rows[0][0], SqlValue::Bit(false));
    assert_eq!(rs_untrust.rows[0][1], SqlValue::Bit(true));

    // Clean bad row, then WITH CHECK CHECK ALL succeeds & resets is_not_trusted=0
    sess.execute_batch(
        "DELETE FROM dbo.OrdV064 WHERE id = 2;
         ALTER TABLE dbo.OrdV064 WITH CHECK CHECK CONSTRAINT ALL;",
    )
    .unwrap();
    let rs_trust = first_rs(
        sess.execute_batch(
            "SELECT is_disabled, is_not_trusted FROM sys.check_constraints WHERE name = N'CK_Pos';",
        )
        .unwrap(),
    );
    assert_eq!(rs_trust.rows[0][0], SqlValue::Bit(false));
    assert_eq!(rs_trust.rows[0][1], SqlValue::Bit(false));

    // 2. OPENQUERY
    sess.execute_batch("EXEC sp_addlinkedserver @server = N'RemoteA';")
        .unwrap();
    let rs_oq = first_rs(
        sess.execute_batch("SELECT k, sql_txt FROM OPENQUERY(RemoteA, 'SELECT 42 AS k');")
            .unwrap(),
    );
    assert_eq!(rs_oq.rows[0][0], SqlValue::Int(42));
    assert_eq!(rs_oq.rows[0][1], SqlValue::String("SELECT 42 AS k".into()));

    // 3. Partitioning (RANGE LEFT, RANGE RIGHT, sys views, $PARTITION)
    sess.execute_batch(
        "CREATE PARTITION FUNCTION pf_left (INT) AS RANGE LEFT FOR VALUES (10, 20);
         CREATE PARTITION FUNCTION pf_right (INT) AS RANGE RIGHT FOR VALUES (10, 20);
         CREATE PARTITION SCHEME ps_left AS PARTITION pf_left ALL TO ([PRIMARY]);",
    )
    .unwrap();
    let rs_part = first_rs(
        sess.execute_batch(
            "SELECT
                $PARTITION.pf_left(NULL),
                $PARTITION.pf_left(10),
                $PARTITION.pf_left(11),
                $PARTITION.pf_left(20),
                $PARTITION.pf_left(25),
                $PARTITION.pf_right(9),
                $PARTITION.pf_right(10),
                $PARTITION.pf_right(19),
                $PARTITION.pf_right(20),
                (SELECT COUNT(*) FROM sys.partition_functions),
                (SELECT COUNT(*) FROM sys.partition_schemes);",
        )
        .unwrap(),
    );
    assert_eq!(rs_part.rows[0][0], SqlValue::Int(1));
    assert_eq!(rs_part.rows[0][1], SqlValue::Int(1));
    assert_eq!(rs_part.rows[0][2], SqlValue::Int(2));
    assert_eq!(rs_part.rows[0][3], SqlValue::Int(2));
    assert_eq!(rs_part.rows[0][4], SqlValue::Int(3));
    assert_eq!(rs_part.rows[0][5], SqlValue::Int(1));
    assert_eq!(rs_part.rows[0][6], SqlValue::Int(2));
    assert_eq!(rs_part.rows[0][7], SqlValue::Int(2));
    assert_eq!(rs_part.rows[0][8], SqlValue::Int(3));
    assert_eq!(rs_part.rows[0][9], SqlValue::Int(2));
    assert_eq!(rs_part.rows[0][10], SqlValue::Int(1));
    sess.execute_batch("DROP PARTITION SCHEME ps_left; DROP PARTITION FUNCTION pf_left; DROP PARTITION FUNCTION pf_right;")
        .unwrap();

    // 4. Fixed DB roles + Ownership chaining + Dynamic SQL chain break + DDL cache invalidation
    sess.execute_batch(
        "CREATE USER reader_u WITHOUT LOGIN;
         EXEC sp_addrolemember N'db_datareader', N'reader_u';
GO
         CREATE PROCEDURE dbo.usp_ReadOrd AS BEGIN SELECT COUNT(*) FROM dbo.OrdV064; END;
GO
         CREATE PROCEDURE dbo.usp_DynOrd AS BEGIN EXEC sp_executesql N'SELECT COUNT(*) FROM dbo.OrdV064'; END;
GO
         GRANT EXECUTE ON dbo.usp_ReadOrd TO reader_u;
         GRANT EXECUTE ON dbo.usp_DynOrd TO reader_u;
         CREATE USER ddl_u WITHOUT LOGIN;
         EXEC sp_addrolemember N'db_ddladmin', N'ddl_u';",
    )
    .unwrap();

    // Check reader_u can SELECT, cannot INSERT (229), cannot CREATE TABLE (262)
    sess.execute_batch("EXECUTE AS USER = 'reader_u';").unwrap();
    let rs_r = first_rs(sess.execute_batch("SELECT COUNT(*) FROM dbo.OrdV064;").unwrap());
    assert_eq!(rs_r.rows[0][0], SqlValue::Int(1));
    assert_eq!(
        sess.execute_batch("INSERT INTO dbo.OrdV064 VALUES (10, 1, 5);").unwrap_err().number,
        229
    );
    assert_eq!(
        sess.execute_batch("CREATE TABLE dbo.DeniedTbl (id INT);").unwrap_err().number,
        262
    );
    sess.execute_batch("REVERT;").unwrap();

    // Add db_denydatareader -> direct SELECT denied, dbo proc ownership chaining allowed, dynamic SQL denied
    sess.execute_batch("EXEC sp_addrolemember N'db_denydatareader', N'reader_u';")
        .unwrap();
    sess.execute_batch("EXECUTE AS USER = 'reader_u';").unwrap();
    assert_eq!(
        sess.execute_batch("SELECT COUNT(*) FROM dbo.OrdV064;").unwrap_err().number,
        229
    );
    let rs_chain = first_rs(sess.execute_batch("EXEC dbo.usp_ReadOrd;").unwrap());
    assert_eq!(rs_chain.rows[0][0], SqlValue::Int(1));
    assert_eq!(
        sess.execute_batch("EXEC dbo.usp_DynOrd;").unwrap_err().number,
        229
    );
    sess.execute_batch("REVERT;").unwrap();

    // db_ddladmin + DDL cache invalidation
    sess.execute_batch("EXECUTE AS USER = 'ddl_u';").unwrap();
    sess.execute_batch("CREATE TABLE dbo.DdlU (id INT); ALTER TABLE dbo.DdlU ADD tag VARCHAR(20) NULL;")
        .unwrap();
    sess.execute_batch("REVERT;").unwrap();
    let rs_ddl = first_rs(sess.execute_batch("SELECT id, tag FROM dbo.DdlU;").unwrap());
    assert_eq!(rs_ddl.columns.len(), 2);
}

#[test]
fn v067_uddt_temp_bulk_insert_exec_output_and_columns_updated() {
    use pockettsql_types::{ResultSet, SqlType};
    let inst = Instance::in_memory().unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();
    let first_rs = |outs: Vec<ExecOutput>| -> ResultSet {
        outs.into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .expect("expected result set")
    };

    // 1. Scalar UDDTs via CREATE TYPE ... FROM ... and sp_addtype / sp_droptype
    sess.execute_batch(
        "CREATE TYPE dbo.PhoneType FROM NVARCHAR(20) NOT NULL;
         EXEC sp_addtype @typename = 'dbo.MoneyAmt', @phystype = 'decimal(10, 2)', @nulltype = 'NOT NULL';
         CREATE TABLE dbo.CustomersV067 (
             Id INT IDENTITY(1,1) PRIMARY KEY,
             Phone dbo.PhoneType,
             Bal dbo.MoneyAmt
         );
GO
         CREATE FUNCTION dbo.fn_EchoPhone(@p dbo.PhoneType) RETURNS dbo.PhoneType
         AS BEGIN
             RETURN @p;
         END;
GO
         DECLARE @ph dbo.PhoneType = N'+905551112233';
         INSERT INTO dbo.CustomersV067 (Phone, Bal) VALUES (dbo.fn_EchoPhone(@ph), 42.5);",
    )
    .unwrap();

    let rs_cust = first_rs(
        sess.execute_batch(
            "SELECT Phone, Bal FROM dbo.CustomersV067;
             SELECT name, is_user_defined, is_nullable FROM sys.types WHERE is_user_defined = 1 AND is_table_type = 0 ORDER BY name;
             SELECT DOMAIN_NAME, DATA_TYPE FROM INFORMATION_SCHEMA.DOMAINS WHERE DATA_TYPE <> 'table type' ORDER BY DOMAIN_NAME;",
        )
        .unwrap(),
    );
    assert_eq!(rs_cust.rows[0][0], SqlValue::String("+905551112233".into()));
    assert_eq!(rs_cust.rows[0][1].to_display_string(), "42.50");

    // NOT NULL inherited from dbo.PhoneType must reject NULL
    assert!(
        sess.execute_batch("INSERT INTO dbo.CustomersV067 (Phone, Bal) VALUES (NULL, 1.0);")
            .is_err()
    );

    let rs_sys_ty = sess
        .execute_batch(
            "SELECT name, is_user_defined, is_nullable FROM sys.types WHERE is_user_defined = 1 AND is_table_type = 0 ORDER BY name;",
        )
        .unwrap();
    let rs_ty = first_rs(rs_sys_ty);
    assert_eq!(rs_ty.rows.len(), 2);
    assert_eq!(rs_ty.rows[0][0], SqlValue::String("MoneyAmt".into()));
    assert_eq!(rs_ty.rows[1][0], SqlValue::String("PhoneType".into()));

    // Drop UDDTs via DROP TYPE and sp_droptype
    sess.execute_batch(
        "CREATE TYPE dbo.TempAlias FROM INT NULL;
         DROP TYPE dbo.TempAlias;
         EXEC sp_addtype 'dbo.TempAlias2', 'INT', 'NULL';
         EXEC sp_droptype 'dbo.TempAlias2';",
    )
    .unwrap();

    // 2. #temp BulkCopy (INSERT BULK + apply_bulk_load)
    sess.execute_batch("CREATE TABLE #BulkTemp (Id INT NOT NULL, Label NVARCHAR(30) NOT NULL);")
        .unwrap();
    sess.execute_batch("INSERT BULK #BulkTemp (Id INT, Label NVARCHAR(30));")
        .unwrap();
    let bulk_rows = vec![
        vec![SqlValue::Int(10), SqlValue::String("ten".into())],
        vec![SqlValue::Int(20), SqlValue::String("twenty".into())],
    ];
    let inserted = sess
        .execute_bulk_rows(&["Id".into(), "Label".into()], bulk_rows)
        .unwrap();
    assert_eq!(inserted, 2);
    let rs_bt = first_rs(
        sess.execute_batch("SELECT Id, Label FROM #BulkTemp ORDER BY Id;").unwrap(),
    );
    assert_eq!(rs_bt.rows.len(), 2);
    assert_eq!(rs_bt.rows[1][1], SqlValue::String("twenty".into()));

    // 3. INSERT ... EXEC ... OUTPUT & EXEC ... WITH RESULT SETS
    sess.execute_batch(
        "CREATE PROCEDURE dbo.usp_GenItems @n INT AS
         BEGIN
             SELECT @n AS Code, N'item_' + CAST(@n AS NVARCHAR(10)) AS Name;
         END;
         CREATE TABLE dbo.DestV067 (
             Id INT IDENTITY(100, 1) PRIMARY KEY,
             Code INT NOT NULL,
             Name NVARCHAR(40) NOT NULL
         );
         CREATE TABLE #CapOut (NewId INT, NewName NVARCHAR(40));",
    ).unwrap();
    for clause in ["OUTPUT INSERTED.Id", "OUTPUT INSERTED.Id, INSERTED.Name INTO #CapOut (NewId, NewName)"] {
        let error = sess.execute_batch(&format!(
            "INSERT INTO dbo.DestV067 (Code, Name) {clause} EXEC dbo.usp_GenItems @n = 7;"
        )).unwrap_err();
        assert_eq!(error.number, 483);
    }
    for table in ["dbo.DestV067", "#CapOut"] {
        assert!(first_rs(sess.execute_batch(&format!("SELECT * FROM {table}")).unwrap()).rows.is_empty());
    }
    sess.execute_batch(
        "INSERT INTO dbo.DestV067 (Code, Name) EXEC dbo.usp_GenItems @n = 7;
         INSERT #CapOut (NewId, NewName) SELECT Id, Name FROM dbo.DestV067;",
    )
    .unwrap();
    let rs_cap = first_rs(sess.execute_batch("SELECT NewId, NewName FROM #CapOut;").unwrap());
    assert_eq!(rs_cap.rows.len(), 1);
    assert_eq!(rs_cap.rows[0][0], SqlValue::Int(100));
    assert_eq!(rs_cap.rows[0][1], SqlValue::String("item_7".into()));

    let rs_wrs = first_rs(
        sess.execute_batch(
            "EXEC dbo.usp_GenItems @n = 9 WITH RESULT SETS ((ItemCode BIGINT NOT NULL, ItemLabel NVARCHAR(50) NULL));",
        )
        .unwrap(),
    );
    assert_eq!(rs_wrs.columns[0].name, "ItemCode");
    assert_eq!(rs_wrs.columns[0].sql_type, SqlType::BigInt);
    assert_eq!(rs_wrs.rows[0][0], SqlValue::BigInt(9));
    assert_eq!(rs_wrs.rows[0][1], SqlValue::String("item_9".into()));

    assert_eq!(
        sess.execute_batch("EXEC dbo.usp_GenItems @n = 1 WITH RESULT SETS NONE;")
            .unwrap_err()
            .number,
        11535
    );
    assert_eq!(
        sess.execute_batch("EXEC dbo.usp_GenItems @n = 1 WITH RESULT SETS ((OnlyOne INT));")
            .unwrap_err()
            .number,
        11537
    );

    // 4. Trigger UPDATE(col) and COLUMNS_UPDATED()
    sess.execute_batch(
        "CREATE TABLE dbo.AuditTarget (Id INT PRIMARY KEY, A INT, B NVARCHAR(20), C INT);
         CREATE TABLE dbo.AuditLog (Ev NVARCHAR(20), UpdB BIT, Mask VARBINARY(16));
GO
         CREATE TRIGGER dbo.tr_AuditTarget ON dbo.AuditTarget AFTER INSERT, UPDATE AS
         BEGIN
             INSERT INTO dbo.AuditLog (Ev, UpdB, Mask)
             SELECT CASE WHEN EXISTS(SELECT 1 FROM deleted) THEN N'UPD' ELSE N'INS' END,
                    CASE WHEN UPDATE(B) THEN CAST(1 AS BIT) ELSE CAST(0 AS BIT) END,
                    COLUMNS_UPDATED();
         END;
         INSERT INTO dbo.AuditTarget (Id, A, B, C) VALUES (1, 10, N'x', 30);
         UPDATE dbo.AuditTarget SET A = 11 WHERE Id = 1;
         UPDATE dbo.AuditTarget SET B = N'y', C = 31 WHERE Id = 1;",
    )
    .unwrap();
    let rs_aud = first_rs(
        sess.execute_batch("SELECT Ev, CAST(UpdB AS INT), Mask FROM dbo.AuditLog ORDER BY Ev, UpdB;")
            .unwrap(),
    );
    assert_eq!(rs_aud.rows.len(), 3);
    // INSERT sets all 4 bits (0x0F); UPDATE A sets bit 1 (0x02); UPDATE B,C sets bits 2&3 (0x0C)
    let masks: Vec<(String, i64, Vec<u8>)> = rs_aud
        .rows
        .iter()
        .map(|r| {
            let b = match &r[2] {
                SqlValue::Binary(v) => v.clone(),
                _ => Vec::new(),
            };
            (
                r[0].to_display_string(),
                r[1].as_i64().unwrap().unwrap(),
                b,
            )
        })
        .collect();
    assert!(masks.contains(&("INS".into(), 1, vec![0x0F])));
    assert!(masks.contains(&("UPD".into(), 0, vec![0x02])));
    assert!(masks.contains(&("UPD".into(), 1, vec![0x0C])));
}

#[test]
fn v068_scrollable_cursors_procid_set_options_and_waitfor_time() {
    use pockettsql_types::ResultSet;
    let inst = Instance::in_memory().unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();
    let first_rs = |outs: Vec<ExecOutput>| -> ResultSet {
        outs.into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .expect("expected result set")
    };

    // 1. Scrollable cursor (FIRST/LAST/PRIOR/NEXT/ABSOLUTE/RELATIVE) + CURSOR_STATUS + @@CURSOR_ROWS
    sess.execute_batch(
        "CREATE TABLE dbo.CurSrc (Id INT PRIMARY KEY, Val NVARCHAR(10));
         INSERT INTO dbo.CurSrc VALUES (1, N'one'), (2, N'two'), (3, N'three'), (4, N'four');
         DECLARE @a INT, @b INT, @c INT, @d INT, @e INT, @f INT;
         DECLARE @st_closed SMALLINT, @st_open SMALLINT, @cr_open INT;
         DECLARE c_scroll CURSOR LOCAL SCROLL STATIC FOR SELECT Id FROM dbo.CurSrc ORDER BY Id;
         SET @st_closed = CURSOR_STATUS('local', 'c_scroll');
         OPEN c_scroll;
         SET @st_open = CURSOR_STATUS('local', 'c_scroll');
         SET @cr_open = @@CURSOR_ROWS;
         FETCH LAST FROM c_scroll INTO @a;
         FETCH PRIOR FROM c_scroll INTO @b;
         FETCH FIRST FROM c_scroll INTO @c;
         FETCH NEXT FROM c_scroll INTO @d;
         FETCH ABSOLUTE 4 FROM c_scroll INTO @e;
         FETCH RELATIVE -2 FROM c_scroll INTO @f;
         CLOSE c_scroll;
         DEALLOCATE c_scroll;
         SELECT @st_closed AS st_closed, @st_open AS st_open, @cr_open AS cr_open,
                @a AS last_v, @b AS prior_v, @c AS first_v, @d AS next_v, @e AS abs_v, @f AS rel_v,
                CURSOR_STATUS('local', 'c_scroll') AS st_dealloc;",
    )
    .unwrap();
    // Re-run into a persistent check table to inspect returned values cleanly:
    let rs_cur = first_rs(
        sess.execute_batch(
            "DECLARE @a INT, @b INT, @c INT, @d INT, @e INT, @f INT;
             DECLARE @st_closed SMALLINT, @st_open SMALLINT, @cr_open INT;
             DECLARE c_s2 CURSOR LOCAL SCROLL STATIC FOR SELECT Id FROM dbo.CurSrc ORDER BY Id;
             SET @st_closed = CURSOR_STATUS('local', 'c_s2');
             OPEN c_s2;
             SET @st_open = CURSOR_STATUS('local', 'c_s2');
             SET @cr_open = @@CURSOR_ROWS;
             FETCH LAST FROM c_s2 INTO @a;
             FETCH PRIOR FROM c_s2 INTO @b;
             FETCH FIRST FROM c_s2 INTO @c;
             FETCH NEXT FROM c_s2 INTO @d;
             FETCH ABSOLUTE 4 FROM c_s2 INTO @e;
             FETCH RELATIVE -2 FROM c_s2 INTO @f;
             CLOSE c_s2;
             DEALLOCATE c_s2;
             SELECT @st_closed, @st_open, @cr_open, @a, @b, @c, @d, @e, @f, CURSOR_STATUS('local', 'c_s2');",
        )
        .unwrap(),
    );
    assert_eq!(rs_cur.rows[0][0], SqlValue::SmallInt(-1));
    assert_eq!(rs_cur.rows[0][1], SqlValue::SmallInt(1));
    assert_eq!(rs_cur.rows[0][2], SqlValue::Int(4));
    assert_eq!(rs_cur.rows[0][3], SqlValue::Int(4)); // LAST
    assert_eq!(rs_cur.rows[0][4], SqlValue::Int(3)); // PRIOR
    assert_eq!(rs_cur.rows[0][5], SqlValue::Int(1)); // FIRST
    assert_eq!(rs_cur.rows[0][6], SqlValue::Int(2)); // NEXT
    assert_eq!(rs_cur.rows[0][7], SqlValue::Int(4)); // ABSOLUTE 4
    assert_eq!(rs_cur.rows[0][8], SqlValue::Int(2)); // RELATIVE -2
    assert_eq!(rs_cur.rows[0][9], SqlValue::SmallInt(-3)); // deallocated

    // Forward-only non-NEXT -> Msg 16911
    let err_fo = sess
        .execute_batch(
            "DECLARE c_fo CURSOR FORWARD_ONLY FOR SELECT Id FROM dbo.CurSrc ORDER BY Id;
             OPEN c_fo;
             FETCH PRIOR FROM c_fo;",
        )
        .unwrap_err();
    assert_eq!(err_fo.number, 16911);
    let _ = sess.execute_batch("CLOSE GLOBAL c_fo; DEALLOCATE GLOBAL c_fo;");

    // 2. DECLARE @c CURSOR, SET @c = CURSOR FOR ..., CURSOR VARYING OUTPUT SP
    let rs_cvar = first_rs(
        sess.execute_batch(
            "CREATE PROCEDURE dbo.usp_OpenOutCur @out_cur CURSOR VARYING OUTPUT AS
             BEGIN
                 SET @out_cur = CURSOR SCROLL FOR SELECT Id FROM dbo.CurSrc ORDER BY Id DESC;
                 OPEN @out_cur;
             END;
             DECLARE @mc CURSOR, @st_unassigned SMALLINT, @v1 INT, @v2 INT;
             SET @st_unassigned = CURSOR_STATUS('variable', '@mc');
             EXEC dbo.usp_OpenOutCur @out_cur = @mc OUTPUT;
             FETCH NEXT FROM @mc INTO @v1;
             FETCH LAST FROM @mc INTO @v2;
             SELECT @st_unassigned, CURSOR_STATUS('variable', '@mc'), @v1, @v2;
             CLOSE @mc;
             DEALLOCATE @mc;",
        )
        .unwrap(),
    );
    assert_eq!(rs_cvar.rows[0][0], SqlValue::SmallInt(-2));
    assert_eq!(rs_cvar.rows[0][1], SqlValue::SmallInt(1));
    assert_eq!(rs_cvar.rows[0][2], SqlValue::Int(4));
    assert_eq!(rs_cvar.rows[0][3], SqlValue::Int(1));

    // 3. @@PROCID (top-level 0, inside SP, inside UDF, inside trigger) + @@DBTS + @@TEXTSIZE + @@MAX_PRECISION + @@SERVICENAME
    let rs_sys = first_rs(
        sess.execute_batch(
            "CREATE PROCEDURE dbo.usp_PidCheck AS BEGIN SELECT @@PROCID AS p; END;
             GO
             CREATE FUNCTION dbo.fn_PidCheck() RETURNS INT AS BEGIN RETURN @@PROCID; END;
             GO
             CREATE TABLE dbo.PidTrigTbl (Id INT PRIMARY KEY);
             CREATE TABLE dbo.PidTrigLog (Pid INT);
             GO
             CREATE TRIGGER dbo.tr_PidCheck ON dbo.PidTrigTbl AFTER INSERT AS
             BEGIN
                 INSERT INTO dbo.PidTrigLog (Pid) VALUES (@@PROCID);
             END;
             GO
             INSERT INTO dbo.PidTrigTbl (Id) VALUES (1);
             SELECT @@PROCID AS top_pid, dbo.fn_PidCheck() AS fn_pid,
                    (SELECT TOP 1 Pid FROM dbo.PidTrigLog) AS tr_pid,
                    @@MAX_PRECISION AS max_p, @@SERVICENAME AS svc, @@TEXTSIZE AS ts, @@DBTS AS dbts;",
        )
        .unwrap(),
    );
    assert_eq!(rs_sys.rows[0][0], SqlValue::Int(0));
    assert!(rs_sys.rows[0][1].as_i64().unwrap().unwrap() > 0);
    assert!(rs_sys.rows[0][2].as_i64().unwrap().unwrap() > 0);
    assert_eq!(rs_sys.rows[0][3], SqlValue::TinyInt(38));
    assert_eq!(rs_sys.rows[0][4], SqlValue::String("MSSQLSERVER".into()));
    assert_eq!(rs_sys.rows[0][5], SqlValue::Int(2_147_483_647));
    assert!(matches!(rs_sys.rows[0][6], SqlValue::Binary(ref b) if b.len() == 8));
    let rs_sp_pid = first_rs(sess.execute_batch("EXEC dbo.usp_PidCheck;").unwrap());
    assert!(rs_sp_pid.rows[0][0].as_i64().unwrap().unwrap() > 0);

    // 4. SET TEXTSIZE, SET NOEXEC, SET SHOWPLAN_ALL, SET NUMERIC_ROUNDABORT
    let rs_ts = first_rs(
        sess.execute_batch(
            "SET TEXTSIZE 4;
             SELECT N'abcdefg' AS s, @@TEXTSIZE AS ts;",
        )
        .unwrap(),
    );
    assert_eq!(rs_ts.rows[0][0], SqlValue::String("abcd".into()));
    assert_eq!(rs_ts.rows[0][1], SqlValue::Int(4));
    sess.execute_batch("SET TEXTSIZE -1;").unwrap();

    let noexec_outs = sess
        .execute_batch(
            "SET NOEXEC ON;
             INSERT INTO dbo.CurSrc VALUES (999, N'skip');
             SELECT 1 AS skipped;
             SET NOEXEC OFF;",
        )
        .unwrap();
    assert!(!noexec_outs.iter().any(|o| matches!(o, ExecOutput::ResultSet(_))));
    let rs_after_noexec = first_rs(
        sess.execute_batch("SELECT COUNT(*) FROM dbo.CurSrc WHERE Id = 999;")
            .unwrap(),
    );
    assert_eq!(rs_after_noexec.rows[0][0], SqlValue::Int(0));

    let rs_spa = first_rs(
        sess.execute_batch(
            "SET SHOWPLAN_ALL ON;
             SELECT Id, Val FROM dbo.CurSrc WHERE Id = 1;
             SET SHOWPLAN_ALL OFF;",
        )
        .unwrap(),
    );
    assert_eq!(rs_spa.columns.len(), 18);
    assert_eq!(rs_spa.columns[0].name, "StmtText");
    assert_eq!(rs_spa.columns[4].name, "PhysicalOp");

    let err_ra = sess
        .execute_batch(
            "SET NUMERIC_ROUNDABORT ON;
             SELECT CAST(1.234 AS DECIMAL(5, 2));",
        )
        .unwrap_err();
    assert_eq!(err_ra.number, 8115);
    sess.execute_batch("SET NUMERIC_ROUNDABORT OFF;").unwrap();

    // 5. WAITFOR TIME
    sess.execute_batch(
        "DECLARE @t VARCHAR(12) = CONVERT(VARCHAR(12), DATEADD(MILLISECOND, 30, GETDATE()), 114);
         WAITFOR TIME @t;",
    )
    .unwrap();
}

#[test]
fn v069_babelfish_functions_and_server_db_roles() {
    use pockettsql_types::ResultSet;
    let inst = Instance::in_memory().unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();
    let first_rs = |outs: Vec<ExecOutput>| -> ResultSet {
        outs.into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .expect("expected result set")
    };

    // 1. Date constructors + Msg 289 on invalid parts
    let rs_dt = first_rs(
        sess.execute_batch(
            "SELECT CAST(DATETIMEFROMPARTS(2025, 6, 15, 14, 30, 5, 123) AS NVARCHAR(30)),
                    CAST(SMALLDATETIMEFROMPARTS(2025, 6, 15, 14, 30) AS NVARCHAR(30)),
                    CAST(DATETIMEOFFSETFROMPARTS(2025, 6, 15, 14, 30, 5, 50, 3, 0, 2) AS NVARCHAR(40)),
                    DATETIMEFROMPARTS(2025, NULL, 1, 0, 0, 0, 0);",
        )
        .unwrap(),
    );
    assert_eq!(rs_dt.rows[0][0].to_display_string(), "Jun 15 2025  2:30PM");
    assert_eq!(rs_dt.rows[0][1].to_display_string(), "Jun 15 2025  2:30PM");
    assert!(rs_dt.rows[0][2].to_display_string().contains("+03:00"));
    assert_eq!(rs_dt.rows[0][3], SqlValue::Null);

    assert_eq!(
        sess.execute_batch("SELECT DATETIMEFROMPARTS(2025, 2, 30, 0, 0, 0, 0);")
            .unwrap_err()
            .number,
        289
    );
    assert_eq!(
        sess.execute_batch("SELECT SMALLDATETIMEFROMPARTS(2080, 1, 1, 0, 0);")
            .unwrap_err()
            .number,
        289
    );
    assert_eq!(
        sess.execute_batch("SELECT DATETIMEOFFSETFROMPARTS(2025, 1, 1, 0, 0, 0, 0, 15, 0, 0);")
            .unwrap_err()
            .number,
        289
    );

    // 2. CONNECTIONPROPERTY, SESSIONPROPERTY, FILEGROUP_*, FULLTEXTSERVICEPROPERTY, CURRENT_REQUEST_ID, MIN_ACTIVE_ROWVERSION
    let rs_props = first_rs(
        sess.execute_batch(
            "SET ANSI_NULLS OFF;
             SELECT CONNECTIONPROPERTY('net_transport'),
                    CONNECTIONPROPERTY('protocol_type'),
                    CONNECTIONPROPERTY('auth_scheme'),
                    CONNECTIONPROPERTY('client_net_address'),
                    SESSIONPROPERTY('ANSI_NULLS'),
                    SESSIONPROPERTY('QUOTED_IDENTIFIER'),
                    SESSIONPROPERTY('UNKNOWN_PROP'),
                    FILEGROUP_NAME(1),
                    FILEGROUP_ID(N'PRIMARY'),
                    FILEGROUP_ID(N'MISSING'),
                    FULLTEXTSERVICEPROPERTY('IsFulltextInstalled'),
                    CURRENT_REQUEST_ID(),
                    CASE WHEN MIN_ACTIVE_ROWVERSION() > @@DBTS THEN 1 ELSE 0 END;
             SET ANSI_NULLS ON;",
        )
        .unwrap(),
    );
    assert_eq!(rs_props.rows[0][0], SqlValue::String("TCP".into()));
    assert_eq!(rs_props.rows[0][1], SqlValue::String("TSQL".into()));
    assert_eq!(rs_props.rows[0][2], SqlValue::String("SQL".into()));
    assert_eq!(rs_props.rows[0][3], SqlValue::String("127.0.0.1".into()));
    assert_eq!(rs_props.rows[0][4], SqlValue::Variant { base_type: Box::new(pockettsql_types::SqlType::Int), value: Box::new(SqlValue::Int(0)) });
    assert_eq!(rs_props.rows[0][5], SqlValue::Variant { base_type: Box::new(pockettsql_types::SqlType::Int), value: Box::new(SqlValue::Int(1)) });
    assert_eq!(rs_props.rows[0][6], SqlValue::Null);
    assert_eq!(rs_props.rows[0][7], SqlValue::String("PRIMARY".into()));
    assert_eq!(rs_props.rows[0][8], SqlValue::Int(1));
    assert_eq!(rs_props.rows[0][9], SqlValue::Null);
    assert_eq!(rs_props.rows[0][10], SqlValue::Int(1));
    assert!(rs_props.rows[0][11].as_i64().unwrap().unwrap() >= 1);
    assert_eq!(rs_props.rows[0][12], SqlValue::Int(1));

    // 3. CURRENT_TRANSACTION_ID steady within BEGIN TRAN, advances across auto-commit
    let rs_tx = first_rs(
        sess.execute_batch(
            "BEGIN TRAN;
             DECLARE @t1 BIGINT = CURRENT_TRANSACTION_ID();
             DECLARE @t2 BIGINT = CURRENT_TRANSACTION_ID();
             COMMIT;
             DECLARE @t3 BIGINT = CURRENT_TRANSACTION_ID();
             SELECT @t1, @t2, @t3;",
        )
        .unwrap(),
    );
    let t1 = rs_tx.rows[0][0].as_i64().unwrap().unwrap();
    let t2 = rs_tx.rows[0][1].as_i64().unwrap().unwrap();
    let t3 = rs_tx.rows[0][2].as_i64().unwrap().unwrap();
    assert_eq!(t1, t2);
    assert!(t3 > t1);

    // 4. INDEXKEY_PROPERTY & STATS_DATE
    sess.execute_batch(
        "CREATE TABLE dbo.IdxStatsTbl (Id INT NOT NULL PRIMARY KEY, Code INT NOT NULL);
         CREATE NONCLUSTERED INDEX IX_IdxStatsTbl_Code ON dbo.IdxStatsTbl (Code DESC);",
    )
    .unwrap();
    let rs_meta = first_rs(
        sess.execute_batch(
            "DECLARE @oid INT = OBJECT_ID('dbo.IdxStatsTbl');
             DECLARE @iid INT = (SELECT index_id FROM sys.indexes WHERE object_id = @oid AND name = N'IX_IdxStatsTbl_Code');
             SELECT INDEXKEY_PROPERTY(@oid, @iid, 1, N'ColumnId'),
                    INDEXKEY_PROPERTY(@oid, @iid, 1, N'IsDescending'),
                    STATS_DATE(@oid, @iid),
                    STATS_DATE(@oid, 9999);",
        )
        .unwrap(),
    );
    assert_eq!(rs_meta.rows[0][0], SqlValue::Int(2));
    assert_eq!(rs_meta.rows[0][1], SqlValue::Int(1));
    assert!(!rs_meta.rows[0][2].is_null());
    assert_eq!(rs_meta.rows[0][3], SqlValue::Null);

    // 5. Server roles, SUSER_ID/SUSER_SID, IS_SRVROLEMEMBER, IS_ROLEMEMBER & fixed DB roles
    let rs_roles = first_rs(
        sess.execute_batch(
            "CREATE LOGIN app_ops WITH PASSWORD = N'OpsPass!123', CHECK_POLICY = OFF;
             CREATE SERVER ROLE audit_role;
             ALTER SERVER ROLE audit_role ADD MEMBER app_ops;
             EXEC sp_addsrvrolemember N'app_ops', N'dbcreator';
             SELECT SUSER_ID(N'sa'), SUSER_ID(N'app_ops'), SUSER_ID(N'no_such_login'),
                    SUSER_SID(N'sa'), SUSER_SID(N'app_ops'),
                    IS_SRVROLEMEMBER(N'sysadmin', N'sa'),
                    IS_SRVROLEMEMBER(N'audit_role', N'app_ops'),
                    IS_SRVROLEMEMBER(N'dbcreator', N'app_ops'),
                    IS_SRVROLEMEMBER(N'sysadmin', N'app_ops'),
                    IS_SRVROLEMEMBER(N'no_role');",
        )
        .unwrap(),
    );
    assert_eq!(rs_roles.rows[0][0], SqlValue::Int(1));
    assert!(rs_roles.rows[0][1].as_i64().unwrap().unwrap() > 1);
    assert_eq!(rs_roles.rows[0][2], SqlValue::Null);
    assert!(matches!(rs_roles.rows[0][3], SqlValue::Binary(_)));
    assert!(matches!(rs_roles.rows[0][4], SqlValue::Binary(ref b) if b.len() > 1));
    assert_eq!(rs_roles.rows[0][5], SqlValue::Int(1));
    assert_eq!(rs_roles.rows[0][6], SqlValue::Int(1));
    assert_eq!(rs_roles.rows[0][7], SqlValue::Int(1));
    assert_eq!(rs_roles.rows[0][8], SqlValue::Int(0));
    assert_eq!(rs_roles.rows[0][9], SqlValue::Null);

    sess.execute_batch(
        "CREATE TABLE dbo.SecData (Id INT PRIMARY KEY, Note NVARCHAR(20));
         INSERT INTO dbo.SecData VALUES (1, N'ok');
         CREATE USER sec_u FOR LOGIN app_ops;
         CREATE USER acc_u WITHOUT LOGIN;
         CREATE USER w_u WITHOUT LOGIN;
         EXEC sp_addrolemember N'db_accessadmin', N'acc_u';
         EXEC sp_addrolemember N'db_datawriter', N'w_u';
         EXEC sp_addrolemember N'db_securityadmin', N'sec_u';
         SELECT IS_ROLEMEMBER(N'db_securityadmin', N'sec_u'),
                IS_ROLEMEMBER(N'db_owner', N'sec_u'),
                IS_ROLEMEMBER(N'missing_role', N'sec_u');",
    )
    .unwrap();

    // acc_u (db_accessadmin) can CREATE USER, cannot CREATE ROLE (15247)
    sess.execute_batch("EXECUTE AS USER = 'acc_u';").unwrap();
    sess.execute_batch("CREATE USER tmp_u1 WITHOUT LOGIN; DROP USER tmp_u1;")
        .unwrap();
    assert_eq!(
        sess.execute_batch("CREATE ROLE deny_r;").unwrap_err().number,
        15247
    );
    sess.execute_batch("REVERT;").unwrap();

    // w_u (db_datawriter) can INSERT, then db_denydatawriter blocks INSERT (229)
    sess.execute_batch("EXECUTE AS USER = 'w_u';").unwrap();
    sess.execute_batch("INSERT INTO dbo.SecData VALUES (2, N'by_w');").unwrap();
    sess.execute_batch("REVERT;").unwrap();
    sess.execute_batch("EXEC sp_addrolemember N'db_denydatawriter', N'w_u';")
        .unwrap();
    sess.execute_batch("EXECUTE AS USER = 'w_u';").unwrap();
    assert_eq!(
        sess.execute_batch("INSERT INTO dbo.SecData VALUES (3, N'blocked');")
            .unwrap_err()
            .number,
        229
    );
    sess.execute_batch("REVERT;").unwrap();

    // Clean drop of custom server role
    sess.execute_batch(
        "ALTER SERVER ROLE audit_role DROP MEMBER app_ops;
         DROP SERVER ROLE audit_role;",
    )
    .unwrap();
    let rs_after_drop = first_rs(
        sess.execute_batch("SELECT IS_SRVROLEMEMBER(N'audit_role', N'app_ops');")
            .unwrap(),
    );
    assert_eq!(rs_after_drop.rows[0][0], SqlValue::Null);
}

#[test]
fn multi_object_drop_and_var_only_update() {
    let inst = Instance::in_memory().unwrap();
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();

    // Multi-object DROP TABLE (with FK order reversal) and IF EXISTS
    sess.execute_batch(
        "CREATE TABLE dbo.p1 (id INT PRIMARY KEY);
         CREATE TABLE dbo.c1 (id INT PRIMARY KEY, pid INT REFERENCES dbo.p1(id));
         INSERT INTO dbo.p1 VALUES (1);
         INSERT INTO dbo.c1 VALUES (10, 1);
         DROP TABLE dbo.p1, dbo.c1;
         DROP TABLE IF EXISTS dbo.p1, dbo.c1, dbo.nonexistent_tbl;",
    )
    .unwrap();

    // Multi-object DROP VIEW / PROCEDURE / FUNCTION
    sess.execute_batch(
        "CREATE VIEW dbo.v_a AS SELECT 1 AS a;
GO
         CREATE VIEW dbo.v_b AS SELECT 2 AS b;
GO
         DROP VIEW dbo.v_a, dbo.v_b;",
    )
    .unwrap();
    sess.execute_batch(
        "CREATE PROCEDURE dbo.sp_a AS SELECT 1;
GO
         CREATE PROC dbo.sp_b AS SELECT 2;
GO
         DROP PROC dbo.sp_a, dbo.sp_b;",
    )
    .unwrap();
    sess.execute_batch(
        "CREATE FUNCTION dbo.fn_a() RETURNS INT AS BEGIN RETURN 1; END;
GO
         CREATE FUNCTION dbo.fn_b() RETURNS INT AS BEGIN RETURN 2; END;
GO
         DROP FUNCTION dbo.fn_a, dbo.fn_b;",
    )
    .unwrap();

    // Var-only UPDATE (empty column assignments, non-empty var_assignments)
    let outs = sess
        .execute_batch(
            "CREATE TABLE dbo.uv (id INT, val NVARCHAR(20));
             INSERT INTO dbo.uv VALUES (1, N'hello'), (2, N'world');
             DECLARE @x NVARCHAR(20), @rc INT;
             UPDATE dbo.uv SET @x = val WHERE id = 2;
             SET @rc = @@ROWCOUNT;
             SELECT @x, @rc;",
        )
        .unwrap();
    let rs = outs
        .into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r),
            _ => None,
        })
        .unwrap();
    assert_eq!(rs.rows[0][0], SqlValue::String("world".into()));
    assert_eq!(rs.rows[0][1], SqlValue::Int(1));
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
