use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlValue};

fn rows(out: Vec<ExecOutput>) -> Vec<Vec<SqlValue>> {
    out.into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r.rows),
            _ => None,
        })
        .unwrap()
}

#[test]
fn bulk_obeys_outer_rollback_and_statement_atomicity() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE BulkRows(id INT PRIMARY KEY)")
        .unwrap();
    let load = "INSERT BULK BulkRows(id INT)";
    let cols = ["id".to_string()];
    let batch = |values: &[i32]| values.iter().map(|v| vec![SqlValue::Int(*v)]).collect();
    s.execute_batch("BEGIN TRAN").unwrap();
    s.execute_batch(load).unwrap();
    assert_eq!(s.execute_bulk_rows(&cols, batch(&[1, 2])).unwrap(), 2);
    s.execute_batch("ROLLBACK").unwrap();
    assert!(rows(s.execute_batch("SELECT id FROM BulkRows").unwrap()).is_empty());
    s.execute_batch("BEGIN TRAN; INSERT BulkRows VALUES(9)")
        .unwrap();
    s.execute_batch(load).unwrap();
    assert!(s.execute_bulk_rows(&cols, batch(&[3, 3])).is_err());
    s.execute_batch("COMMIT").unwrap();
    assert_eq!(
        rows(s.execute_batch("SELECT id FROM BulkRows").unwrap()),
        batch(&[9])
    );
}

#[test]
fn bulk_rejects_ragged_rows_instead_of_dropping_values() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE BulkRows(id INT); INSERT BULK BulkRows(id INT)")
        .unwrap();
    assert!(
        s.execute_bulk_rows(
            &["id".into()],
            vec![
                vec![SqlValue::Int(1)],
                vec![SqlValue::Int(2), SqlValue::Int(3)]
            ]
        )
        .is_err()
    );
    assert!(rows(s.execute_batch("SELECT id FROM BulkRows").unwrap()).is_empty());
}
