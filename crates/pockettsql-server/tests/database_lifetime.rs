use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlValue};

fn check(engine: &Engine, name: &str, value: i32) {
    let mut s = engine.open_session(name, "sa").unwrap();
    let result = s.execute_batch("SELECT i FROM dbo.Marker").unwrap();
    let ExecOutput::ResultSet(rows) = &result[0] else {
        panic!()
    };
    assert_eq!(rows.rows, vec![vec![SqlValue::Int(value)]], "{name}");
}

fn create(engine: &Engine, name: &str, value: i32) {
    engine.instance().create_database(name).unwrap();
    let mut s = engine.open_session(name, "sa").unwrap();
    s.execute_batch(&format!(
        "CREATE TABLE dbo.Marker(i INT); INSERT dbo.Marker VALUES({value})"
    ))
    .unwrap();
}

#[test]
fn active_bindings_exclude_drop_and_rename() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    create(&engine, "Busy", 1);
    let mut s = engine.open_session("Busy", "sa").unwrap();
    let inst = engine.instance();
    assert_eq!(inst.drop_database("busy", true).unwrap_err().number, 3702);
    assert_eq!(
        inst.rename_database("Busy", "new").unwrap_err().number,
        5030
    );
    s.execute_batch("USE master; SELECT i FROM Busy.dbo.Marker")
        .unwrap();
    assert_eq!(inst.drop_database("busy", false).unwrap_err().number, 3702);
    drop(s);
    inst.drop_database("Busy", false).unwrap();
    create(&engine, "Busy", 2);
    check(&engine, "Busy", 2);
}
