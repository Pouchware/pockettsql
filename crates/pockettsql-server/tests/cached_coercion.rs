use pockettsql_catalog::Instance;
use pockettsql_engine::{CompiledRowSink, Engine, FastCellRef, FastRpcVal};
use pockettsql_types::{ColumnMeta, ExecOutput, SqlDecimal, SqlValue};

#[derive(Default)]
struct Sink(Vec<i64>);

impl CompiledRowSink for Sink {
    fn on_columns(&mut self, _: &[ColumnMeta]) {}
    fn on_row_start(&mut self) {}
    fn on_cell(&mut self, _: &ColumnMeta, cell: FastCellRef<'_>) {
        match cell {
            FastCellRef::Int(v) => self.0.push(v),
            other => panic!("unexpected cell {other:?}"),
        }
    }
}

#[test]
fn cached_predicates_validate_each_value() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE KeysForRead(id INT PRIMARY KEY); INSERT KeysForRead VALUES (0),(1),(2)",
    )
    .unwrap();
    let mut sink = Sink::default();
    let mut run = |v| {
        s.execute_compiled_select_streaming(
            "SELECT id FROM KeysForRead WHERE id=@p",
            "@p TINYINT",
            &[("@p", v)],
            false,
            &mut sink,
        )
    };
    assert_eq!(run(FastRpcVal::Int(1)).unwrap(), Some(1));
    // CachedPredicateConversions on SQL Server 2022 and 2025.
    for (value, source) in [(FastRpcVal::Str("bad"), "nvarchar"), (FastRpcVal::Int(256), "int")] {
        let error = run(value).unwrap_err();
        assert_eq!((error.number, error.severity, error.state), (8114, 16, 1));
        assert_eq!(error.message, format!("Error converting data type {source} to tinyint."));
    }
    assert_eq!(
        run(FastRpcVal::Decimal(SqlDecimal::parse("1.9").unwrap())).unwrap(),
        Some(1)
    );
    assert_eq!(sink.0, [1, 1]);
}

#[test]
fn cached_writes_never_replace_invalid_parameters_with_zero() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Saved(v INT)").unwrap();
    let mut run =
        |v| s.execute_compiled_dml_fast("INSERT Saved(v) VALUES(@p)", "@p SMALLINT", &[("@p", v)]);
    assert!(run(FastRpcVal::Int(3)).unwrap().is_some());
    assert!(run(FastRpcVal::Str("bad")).is_err());
    assert!(run(FastRpcVal::Int(32768)).is_err());
    assert!(run(FastRpcVal::Int(4)).unwrap().is_some());
    let out = s.execute_batch("SELECT v FROM Saved ORDER BY v").unwrap();
    assert!(out.iter().any(|o| matches!(o,ExecOutput::ResultSet(r) if r.rows == vec![vec![SqlValue::Int(3)],vec![SqlValue::Int(4)]])));
}

#[test]
fn bounded_values_have_identical_lengths_on_reuse() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let mut sink = Sink::default();
    for (text, ascii, binary) in [
        ("A😀", "hi", b"12".as_slice()),
        ("😀!", "abc", b"123"),
        ("😀😀", "def", b"456"),
        ("", "", b""),
    ] {
        let result = s
            .execute_compiled_select_streaming(
                "SELECT DATALENGTH(@n),DATALENGTH(@v),DATALENGTH(@b)",
                "@n NVARCHAR(3), @v VARCHAR(2), @b VARBINARY(2)",
                &[
                    ("@n", FastRpcVal::Str(text)),
                    ("@v", FastRpcVal::Str(ascii)),
                    ("@b", FastRpcVal::Bin(binary)),
                ],
                false,
                &mut sink,
            )
            .unwrap();
        assert_eq!(result, Some(1));
    }
    assert_eq!(sink.0, [6, 2, 2, 6, 2, 2, 4, 2, 2, 0, 0, 0]);
}

#[test]
fn cached_writes_cannot_bypass_session_rowcount() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Cap(v INT); INSERT Cap VALUES(1),(2),(3)").unwrap();
    let sql = "UPDATE Cap SET v=@v";
    let args = [("@v", FastRpcVal::Int(4))];
    assert!(s.execute_compiled_dml_fast(sql, "@v INT", &args).unwrap().is_some());
    s.execute_batch("SET ROWCOUNT 1").unwrap();
    assert!(s.execute_compiled_dml_fast(sql, "@v INT", &args).unwrap().is_none());
    let out = s.execute_batch("UPDATE Cap SET v=5; SET ROWCOUNT 0; SELECT COUNT(*) FROM Cap WHERE v=5").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows == vec![vec![SqlValue::Int(1)]])));
    assert!(s.execute_compiled_dml_fast(sql, "@v INT", &args).unwrap().is_some());
}

#[test]
fn last_streamed_cell_can_reject_or_fail_without_reporting_success() {
    struct Reject {
        reject: bool,
        error: Option<pockettsql_types::SqlError>,
    }
    impl CompiledRowSink for Reject {
        fn on_columns(&mut self, _: &[ColumnMeta]) {}
        fn on_row_start(&mut self) {}
        fn on_cell(&mut self, _: &ColumnMeta, _: FastCellRef<'_>) { self.reject = true; }
        fn should_abort(&self) -> bool { self.reject }
        fn take_error(&mut self) -> Option<pockettsql_types::SqlError> { self.error.take() }
    }
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let mut sink = Reject { reject: false, error: Some(pockettsql_types::SqlError::new(8115, 16, 1, "failed cell")) };
    let mut run = |sink: &mut Reject| session.execute_compiled_select_streaming("SELECT 1", "", &[], false, sink);
    assert_eq!(run(&mut sink).unwrap_err().number, 8115);
    sink.reject = false;
    assert_eq!(run(&mut sink).unwrap(), None);
}

#[test]
fn missing_named_arguments_cannot_reuse_another_argument_or_become_null() {
    use pockettsql_engine::{RpcCall, RpcParam};
    use pockettsql_types::SqlType;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Args(a INT,b INT)").unwrap();
    let sql = "INSERT Args VALUES(@a,@b)";
    let def = "@a INT,@b INT";
    let b = ("@b",FastRpcVal::Int(5));
    for warm in [false,true] {
        if warm {
            assert!(s.execute_compiled_dml_fast(sql,def,&[b,("@a",FastRpcVal::Null)]).unwrap().is_some());
        }
        let err = s.execute_compiled_dml_fast(sql,def,&[b]).err().expect("missing @a");
        assert_eq!(err.number,8178);
        let err = s.execute_compiled_select_streaming("SELECT @b",def,&[b],false,&mut Sink::default()).unwrap_err();
        assert_eq!(err.number,8178);
    }
    let text = |value: &str| RpcParam::simple(None,SqlValue::String(value.into()),SqlType::NVarChar(None),false);
    let err = s.execute_rpc(RpcCall {
        proc_name:"sp_executesql".into(),proc_id:None,
        params:vec![text(sql),text(def),RpcParam::simple(Some("@b".into()),SqlValue::Int(5),SqlType::Int,false)]
    }).unwrap_err();
    assert_eq!(err.number,8178);
    let out = s.execute_batch("SELECT a,b FROM Args").unwrap();
    assert!(matches!(&out[0],ExecOutput::ResultSet(r) if r.rows == vec![vec![SqlValue::Null,SqlValue::Int(5)]]));
}

#[test]
fn attached_synonyms_cannot_publish_connection_local_sql_to_shared_plans() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut setup = engine.open_session("master", "sa").unwrap();
    setup.execute_batch("CREATE DATABASE Ext").unwrap();
    setup.execute_batch("USE Ext; CREATE TABLE dbo.RemoteRows(id INT); INSERT dbo.RemoteRows VALUES (12)").unwrap();
    setup.execute_batch("USE master; CREATE SYNONYM dbo.ViaAlias FOR Ext.dbo.RemoteRows").unwrap();
    for _ in 0..2 {
        let mut s = engine.open_session("master","sa").unwrap();
        let sql = "SELECT id FROM dbo.ViaAlias";
        let mut sink = Sink::default();
        match s.execute_compiled_select_streaming(sql, "", &[], false, &mut sink).unwrap() {
            Some(count) => {
                assert_eq!(count,1);
                assert_eq!(sink.0, vec![12]);
            }
            None => {
                let out = s.execute_batch(sql).unwrap();
                let ExecOutput::ResultSet(rs) = &out[0] else {panic!()};
                assert_eq!(rs.rows,vec![vec![SqlValue::Int(12)]]);
            }
        }
    }
}

#[test]
fn change_tracking_retires_warm_compiled_writes() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut admin = engine.open_session("master","sa").unwrap();
    admin.execute_batch("CREATE DATABASE Tracked").unwrap();
    admin.execute_batch("USE Tracked; ALTER DATABASE Tracked SET CHANGE_TRACKING = ON (CHANGE_RETENTION = 2 DAYS); CREATE TABLE T(id INT PRIMARY KEY)").unwrap();
    let mut writer = engine.open_session("Tracked","sa").unwrap();
    let sql = "INSERT T(id) VALUES(@p)";
    assert!(writer.execute_compiled_dml_fast(sql,"@p INT",&[("@p", FastRpcVal::Int(1))]).unwrap().is_some());
    admin.execute_batch("ALTER TABLE T ENABLE CHANGE_TRACKING WITH (TRACK_COLUMNS_UPDATED = ON)").unwrap();
    assert!(writer.execute_compiled_dml_fast(sql,"@p INT",&[("@p", FastRpcVal::Int(2))]).unwrap().is_none());
    writer.execute_batch("INSERT T(id) VALUES(2)").unwrap();
    let out = admin.execute_batch("SELECT id FROM CHANGETABLE(CHANGES dbo.T, 0) AS changes").unwrap();
    let ExecOutput::ResultSet(set) = &out[0] else { panic!() };
    assert_eq!(set.rows, vec![vec![SqlValue::Int(2)]]);
}

#[test]
fn encrypted_column_metadata_excludes_direct_writes_even_if_omitted() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE COLUMN MASTER KEY Cmk WITH (KEY_STORE_PROVIDER_NAME = N'MSSQL_CERTIFICATE_STORE', KEY_PATH = N'CurrentUser/My/TEST');
         CREATE COLUMN ENCRYPTION KEY Cek WITH VALUES (COLUMN_MASTER_KEY = Cmk, ALGORITHM = N'RSA_OAEP', ENCRYPTED_VALUE = 0x01020304AABB);
         CREATE TABLE dbo.ProtectedRows (
             id INT PRIMARY KEY,
             value NVARCHAR(20) ENCRYPTED WITH (
                 COLUMN_ENCRYPTION_KEY = Cek,
                 ENCRYPTION_TYPE = DETERMINISTIC,
                 ALGORITHM = 'AEAD_AES_256_CBC_HMAC_SHA_256'
             ) NULL
         )"
    ).unwrap();
    let sql = "INSERT ProtectedRows(id) VALUES(@id)";
    assert!(s.execute_compiled_dml_fast(sql, "@id INT", &[("@id", FastRpcVal::Int(1))]).unwrap().is_none());
    let result = s.execute_batch("SELECT id FROM ProtectedRows").unwrap();
    let ExecOutput::ResultSet(set) = &result[0] else { panic!() };
    assert!(set.rows.is_empty());
}
