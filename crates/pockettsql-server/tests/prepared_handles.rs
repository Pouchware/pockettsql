use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, RpcCall, RpcParam};
use pockettsql_types::{ExecOutput, SqlType, SqlValue};

fn rpc(name: &str, params: Vec<RpcParam>) -> RpcCall {
    RpcCall {
        proc_name: name.into(),
        proc_id: None,
        params,
    }
}
fn output(name: &str) -> RpcParam {
    RpcParam::simple(Some(name.into()), SqlValue::Null, SqlType::Int, true)
}
fn input(v: i64) -> RpcParam {
    RpcParam::simple(None, SqlValue::BigInt(v), SqlType::BigInt, false)
}
fn text(s: &str) -> RpcParam {
    RpcParam::simple(
        None,
        SqlValue::String(s.into()),
        SqlType::NVarChar(None),
        false,
    )
}
fn handle(out: &[ExecOutput]) -> i64 {
    out.iter()
        .find_map(|o| match o {
            ExecOutput::ReturnValue {
                name,
                value: SqlValue::Int(n),
                ..
            } if name == "@handle" => Some(i64::from(*n)),
            _ => None,
        })
        .unwrap()
}

#[test]
fn oversized_handle_never_executes_or_releases_a_different_statement() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Writes(id INT)").unwrap();
    let h = handle(
        &s.execute_rpc(rpc(
            "sp_prepare",
            vec![output("@handle"), text(""), text("INSERT Writes VALUES(7)")],
        ))
        .unwrap(),
    );
    for delta in [1i64 << 32, -(1i64 << 32)] {
        for name in ["sp_execute", "sp_unprepare"] {
            assert_eq!(
                s.execute_rpc(rpc(name, vec![input(h + delta)]))
                    .unwrap_err()
                    .number,
                8115
            );
        }
    }
    s.execute_rpc(rpc("sp_execute", vec![input(h)])).unwrap();
    s.execute_rpc(rpc("sp_unprepare", vec![input(h)])).unwrap();
    for name in ["sp_execute", "sp_unprepare"] {
        assert_eq!(
            s.execute_rpc(rpc(name, vec![input(h)])).unwrap_err().number,
            8179
        );
    }
    let out = s.execute_batch("SELECT id FROM Writes").unwrap();
    assert!(matches!(&out[0],ExecOutput::ResultSet(rs) if rs.rows==vec![vec![SqlValue::Int(7)]]));
}

#[test]
fn failed_prepexec_does_not_publish_an_unreturned_statement() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let first = handle(
        &s.execute_rpc(rpc(
            "sp_prepare",
            vec![output("@handle"), text(""), text("SELECT 1")],
        ))
        .unwrap(),
    );
    let err = s
        .execute_rpc(rpc(
            "sp_prepexec",
            vec![output("@handle"), text("@a INT"), text("SELECT @a")],
        ))
        .unwrap_err();
    assert_eq!(err.number, 8178);
    assert!(!s.lookup_prepared_into(
        (first + 1).try_into().unwrap(),
        &mut String::new(),
        &mut String::new()
    ));
    s.reset_connection(false).unwrap();
    assert_eq!(
        s.execute_rpc(rpc("sp_execute", vec![input(first)]))
            .unwrap_err()
            .number,
        8179
    );
}

#[test]
fn cursor_prepexec_is_reusable_only_through_cursor_operations() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let h = handle(
        &s.execute_rpc(rpc(
            "sp_cursorprepexec",
            vec![
                output("@handle"),
                output("@cursor"),
                text(""),
                text("SELECT 7 AS id"),
            ],
        ))
        .unwrap(),
    );
    assert!(!s.lookup_prepared_into(
        h.try_into().unwrap(),
        &mut String::new(),
        &mut String::new()
    ));
    s.execute_rpc(rpc("sp_cursorexecute", vec![input(h), output("@cursor")]))
        .unwrap();
    s.execute_rpc(rpc("sp_cursorunprepare", vec![input(h)]))
        .unwrap();
    assert_eq!(
        s.execute_rpc(rpc("sp_cursorexecute", vec![input(h), output("@cursor")]))
            .unwrap_err()
            .number,
        16943
    );
}
