use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlValue};
use std::time::Instant;

#[test]
fn repeated_statement_reads_refresh_while_temp_savepoints_survive() {
    exercise(Engine::new(Instance::in_memory().unwrap()));
    let path = std::env::temp_dir().join(format!("pt-committed-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    exercise(Engine::new(Instance::open_dir(&path).unwrap()));
    std::fs::remove_dir_all(path).unwrap();
}

fn exercise(engine: std::sync::Arc<Engine>) {
    let mut writer = engine.open_session("master", "sa").unwrap();
    let mut reader = engine.open_session("master", "sa").unwrap();
    writer
        .execute_batch("CREATE TABLE ledger(id int PRIMARY KEY, v int); INSERT ledger VALUES(1,0)")
        .unwrap();
    reader.execute_batch("CREATE TABLE #scratch(id int); BEGIN TRAN; INSERT #scratch VALUES(1); SAVE TRAN keep; INSERT #scratch VALUES(2)").unwrap();
    let start = Instant::now();
    for i in 0..100 {
        if i % 10 == 0 {
            writer
                .execute_batch("UPDATE ledger SET v=v+1 WHERE id=1")
                .unwrap();
        }
        let out = reader
            .execute_batch("SELECT v FROM ledger WHERE id=1")
            .unwrap();
        let ExecOutput::ResultSet(set) = &out[0] else {
            panic!("missing row")
        };
        assert_eq!(set.rows, vec![vec![SqlValue::Int(i / 10 + 1)]]);
    }
    eprintln!("100 reads, 10 writer commits: {:?}", start.elapsed());
    reader.rollback_tx(Some("keep")).unwrap();
    reader.commit_tx().unwrap();
    let out = reader.execute_batch("SELECT id FROM #scratch").unwrap();
    let ExecOutput::ResultSet(set) = &out[0] else {
        panic!("missing temp row")
    };
    assert_eq!(set.rows, vec![vec![SqlValue::Int(1)]]);
}
