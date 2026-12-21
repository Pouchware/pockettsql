use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, FastRpcVal, RpcCall, RpcParam};
use pockettsql_types::{ExecOutput, SqlType, SqlValue};

fn text(s: &str) -> RpcParam {
    RpcParam::simple(
        None,
        SqlValue::String(s.into()),
        SqlType::NVarChar(None),
        false,
    )
}

fn args(names: &[&str]) -> Vec<RpcParam> {
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            RpcParam::simple(
                (!name.is_empty()).then(|| name.to_string()),
                SqlValue::Int(i as i32 + 1),
                SqlType::Int,
                false,
            )
        })
        .collect()
}

#[test]
fn invalid_arguments_never_reach_writes() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Received(a INT,b INT)")
        .unwrap();
    let sql = "INSERT Received VALUES (@a,@b)";
    let def = "@a INT,@b INT";
    s.execute_batch("CREATE PROCEDURE ReceivePair @a INT,@b INT AS INSERT Received VALUES (@a,@b)")
        .unwrap();
    for warm in [false, true] {
        if warm {
            assert!(
                s.execute_compiled_dml_fast(
                    sql,
                    def,
                    &[("@B", FastRpcVal::Int(2)), ("@a", FastRpcVal::Int(1))]
                )
                .unwrap()
                .is_some()
            );
        }
        for (names, expected) in [
            (&["@a", "@b", "@A"][..], 8143),
            (&["", "@a", "@b"], 8143),
            (&["@b", ""], 119),
            (&["", "", ""], 8144),
            (&["@a", "@b", "@extra"], 8145),
        ] {
            let fast: Vec<_> = names.iter().map(|n| (*n, FastRpcVal::Int(3))).collect();
            let err = s
                .execute_compiled_dml_fast(sql, def, &fast)
                .err()
                .expect("invalid compiled arguments");
            assert_eq!(err.number, expected, "{names:?}");
            for proc_name in ["sp_executesql", "ReceivePair"] {
                let mut params = if proc_name == "sp_executesql" {
                    vec![text(sql), text(def)]
                } else {
                    vec![]
                };
                params.extend(args(names));
                let err = s
                    .execute_rpc(RpcCall {
                        proc_name: proc_name.into(),
                        proc_id: None,
                        params,
                    })
                    .unwrap_err();
                assert_eq!(err.number, expected, "{proc_name} {names:?}");
            }
        }
    }
    let out = s.execute_batch("SELECT a,b FROM Received").unwrap();
    assert!(
        matches!(&out[0],ExecOutput::ResultSet(r) if r.rows==vec![vec![SqlValue::Int(1),SqlValue::Int(2)]])
    );
}

#[test]
fn unused_arguments_still_convert_on_cache_hits() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Received(a INT)").unwrap();
    let sql = "INSERT Received VALUES (@a)";
    let def = "@a INT,@unused TINYINT";
    for v in [256, 5, 256] {
        let result = s.execute_compiled_dml_fast(
            sql,
            def,
            &[("@unused", FastRpcVal::Int(v)), ("@a", FastRpcVal::Int(1))],
        );
        if v == 5 {
            assert!(result.unwrap().is_some());
        } else {
            assert_eq!(result.err().expect("unused overflow").number, 220);
        }
    }
    let out = s.execute_batch("SELECT a FROM Received").unwrap();
    assert!(matches!(&out[0],ExecOutput::ResultSet(r) if r.rows==vec![vec![SqlValue::Int(1)]]));
}
