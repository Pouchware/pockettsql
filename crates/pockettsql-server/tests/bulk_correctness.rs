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

#[test]
fn bulk_metadata_is_scoped_to_the_negotiated_object_and_shape() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut client = engine.open_session("master", "sa").unwrap();
    let mut ddl = engine.open_session("master", "sa").unwrap();
    ddl.execute_batch("CREATE TABLE Incoming(v INT)").unwrap();
    for change in [
        "ALTER TABLE Incoming ALTER COLUMN v BIGINT",
        "DROP TABLE Incoming; CREATE TABLE Incoming(v BIGINT)",
    ] {
        client.execute_batch("INSERT BULK Incoming(v INT)").unwrap();
        ddl.execute_batch(change).unwrap();
        assert!(
            client
                .execute_bulk_rows(&["v".into()], vec![vec![SqlValue::Int(7)]])
                .is_err(),
            "{change}"
        );
        assert!(rows(ddl.execute_batch("SELECT v FROM Incoming").unwrap()).is_empty());
    }
    client.execute_batch("INSERT BULK Incoming(v INT)").unwrap();
    ddl.execute_batch("CREATE TABLE Unrelated(v INT)").unwrap();
    client
        .execute_bulk_rows(&["v".into()], vec![vec![SqlValue::Int(9)]])
        .unwrap();
    assert_eq!(
        rows(ddl.execute_batch("SELECT v FROM Incoming").unwrap()),
        vec![vec![SqlValue::BigInt(9)]]
    );
}

#[test]
fn implicit_bulk_columns_can_leave_only_default_values() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut client = engine.open_session("master", "sa").unwrap();
    for (table, spec) in [
        ("NativeKeys", "IDENTITY(1,1) PRIMARY KEY"),
        ("CustomKeys", "IDENTITY(1,3)"),
    ] {
        client
            .execute_batch(&format!(
                "CREATE TABLE {table}(id INT {spec}, v INT DEFAULT 17); INSERT BULK {table}"
            ))
            .unwrap();
        client
            .execute_bulk_rows(
                &["id".into()],
                vec![vec![SqlValue::Int(100)], vec![SqlValue::Int(200)]],
            )
            .unwrap();
        let second = if table == "NativeKeys" { 2 } else { 4 };
        assert_eq!(
            rows(
                client
                    .execute_batch(&format!("SELECT id,v FROM {table} ORDER BY id"))
                    .unwrap()
            ),
            vec![
                vec![SqlValue::Int(1), SqlValue::Int(17)],
                vec![SqlValue::Int(second), SqlValue::Int(17)]
            ]
        );
    }
}

#[test]
fn explicit_bulk_identity_preserves_rows_and_generator_extreme() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut client = engine.open_session("master", "sa").unwrap();
    for (table, step, first, last, next) in
        [("AscKeys", 3, 71, 68, 74), ("DescKeys", -3, -71, -68, -74)]
    {
        client.execute_batch(&format!("CREATE TABLE {table}(id INT IDENTITY(10,{step}) PRIMARY KEY, tag INT); INSERT BULK {table}(tag INT,id INT)")).unwrap();
        client
            .execute_bulk_rows(
                &["tag".into(), "id".into()],
                vec![
                    vec![SqlValue::Int(1), SqlValue::Int(first)],
                    vec![SqlValue::Int(2), SqlValue::Int(last)],
                ],
            )
            .unwrap();
        let identity = rows(
            client
                .execute_batch("SELECT CAST(@@IDENTITY AS BIGINT)")
                .unwrap(),
        );
        assert_eq!(identity[0][0], SqlValue::BigInt(i64::from(last)));
        client
            .execute_batch(&format!("INSERT {table}(tag) VALUES(3)"))
            .unwrap();
        let got = rows(
            client
                .execute_batch(&format!("SELECT id FROM {table} ORDER BY tag"))
                .unwrap(),
        );
        assert_eq!(
            got,
            vec![
                vec![SqlValue::Int(first)],
                vec![SqlValue::Int(last)],
                vec![SqlValue::Int(next)]
            ]
        );
    }
}
