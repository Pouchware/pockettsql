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

#[test]
fn bulk_checks_assignments_and_generated_ids_on_regular_and_temp_tables() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for table in ["BulkChecked", "#BulkChecked"] {
        s.execute_batch(&format!(
            "CREATE TABLE {table}(seq INT IDENTITY(10,3), v TINYINT, label NVARCHAR(2))"
        ))
        .unwrap();
        let load = format!("INSERT BULK {table}(v INT,label NVARCHAR(20))");
        let cols = ["v".into(), "label".into()];
        let row = |v, label: &str| vec![SqlValue::Int(v), SqlValue::String(label.into())];
        for bad in [row(256, "x"), row(2, "a😀")] {
            s.execute_batch(&load).unwrap();
            assert!(s.execute_bulk_rows(&cols, vec![row(1, "x"), bad]).is_err());
            assert!(rows(s.execute_batch(&format!("SELECT v FROM {table}")).unwrap()).is_empty());
        }
        s.execute_batch(&load).unwrap();
        s.execute_bulk_rows(&cols, vec![row(255, "😀"), row(4, "z")])
            .unwrap();
        let values = rows(
            s.execute_batch(&format!("SELECT seq,v,label FROM {table} ORDER BY seq"))
                .unwrap(),
        );
        assert_eq!(values[0][1], SqlValue::TinyInt(255));
        assert_eq!(values[0][2], SqlValue::String("😀".into()));
        let last = values[1][0].as_i64().unwrap().unwrap();
        assert_eq!(last - values[0][0].as_i64().unwrap().unwrap(), 3);
        assert_eq!(
            rows(
                s.execute_batch("SELECT CAST(@@IDENTITY AS BIGINT)")
                    .unwrap()
            )[0][0],
            SqlValue::BigInt(last)
        );
    }
}
