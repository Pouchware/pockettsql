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

#[test]
fn bulk_identity_replays_as_one_archive_record() {
    let dir = std::env::temp_dir().join(format!("pql-bulk-wal-{}", std::process::id()));
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let ddl = "CREATE TABLE B(id INT IDENTITY(10,5) PRIMARY KEY, tag INT)";
    s.execute_batch(ddl).unwrap();
    engine.instance().set_wal_archive_dir(Some(dir.clone())).unwrap();
    s.execute_batch("INSERT BULK B(id INT, tag INT)").unwrap();
    let batch = (0..201).map(|i| vec![SqlValue::Int(71+i), SqlValue::Int(i)]).collect();
    s.execute_bulk_rows(&["id".into(), "tag".into()], batch).unwrap();
    let log = engine.instance().wal_archiver().entries_after_seq("master", 0).unwrap();
    engine.instance().set_wal_archive_dir(None).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(log.len(), 1);
    let replica = Engine::new(Instance::in_memory().unwrap());
    let mut r = replica.open_session("master", "sa").unwrap();
    r.execute_batch(ddl).unwrap();
    r.execute_batch(&log[0].sql).unwrap();
    let check = "INSERT B(tag) VALUES (999); SELECT id, tag FROM B ORDER BY id";
    assert_eq!(rows(r.execute_batch(check).unwrap()), rows(s.execute_batch(check).unwrap()));
}

#[test]
fn bulk_generated_identity_preserves_key_order_across_archive_chunks() {
    let dir = std::env::temp_dir().join(format!("pql-bulk-order-{}", std::process::id()));
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let ddl = "CREATE TABLE B(seq INT IDENTITY(100,-3), k INT PRIMARY KEY)";
    s.execute_batch(ddl).unwrap();
    engine.instance().set_wal_archive_dir(Some(dir.clone())).unwrap();
    s.execute_batch("INSERT BULK B(k INT)").unwrap();
    let batch = (0..205).rev().map(|i| vec![SqlValue::Int(i)]).collect();
    assert_eq!(s.execute_bulk_rows(&["k".into()], batch).unwrap(), 205);
    let log = engine.instance().wal_archiver().entries_after_seq("master", 0).unwrap();
    engine.instance().set_wal_archive_dir(None).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(log.len(), 1);
    let replica = Engine::new(Instance::in_memory().unwrap());
    let mut r = replica.open_session("master", "sa").unwrap();
    r.execute_batch(ddl).unwrap();
    r.execute_batch(&log[0].sql).unwrap();
    let check = "INSERT B(k) VALUES (205); SELECT k, seq FROM B ORDER BY k";
    let expected: Vec<_> = (0..206).map(|k| vec![SqlValue::Int(k), SqlValue::Int(100 - 3*k)]).collect();
    assert_eq!(rows(s.execute_batch(check).unwrap()), expected);
    assert_eq!(rows(r.execute_batch(check).unwrap()), expected);
}

#[test]
fn clustered_order_survives_reopen_and_nonclustered_key_binding() {
    let dir = std::env::temp_dir().join(format!("pql-bulk-layout-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(
            "CREATE TABLE Layout(seq INT IDENTITY PRIMARY KEY NONCLUSTERED,
                k INT NOT NULL, CONSTRAINT layout_order UNIQUE CLUSTERED(k DESC));
             CREATE TABLE Child(parent_id INT REFERENCES Layout(seq));"
        ).unwrap();
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        let keys = rows(s.execute_batch(
            "SELECT key_index_id FROM sys.foreign_keys WHERE parent_object_id=OBJECT_ID('dbo.Child')"
        ).unwrap());
        assert_eq!(keys, [vec![SqlValue::Int(2)]]);
        s.execute_batch("INSERT BULK Layout(k INT)").unwrap();
        let batch = [1, 3, 2].into_iter().map(|k| vec![SqlValue::Int(k)]).collect();
        s.execute_bulk_rows(&["k".into()], batch).unwrap();
        let actual = rows(s.execute_batch("SELECT k FROM Layout ORDER BY seq").unwrap());
        assert_eq!(actual, [3, 2, 1].map(|k| vec![SqlValue::Int(k)]));
        let err = s.execute_batch("CREATE CLUSTERED INDEX extra ON Layout(k)").unwrap_err();
        assert_eq!(err.number, 1902);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_bulk_replays_only_the_consumed_identity_range() {
    for step in [1, 7, -3] {
        for mode in ["auto", "commit", "rollback", "abort"] {
            let dir = std::env::temp_dir().join(format!("pql-gap-{}-{step}-{mode}", std::process::id()));
            let ddl = format!("CREATE TABLE B(seq INT IDENTITY(1,{step}), k INT PRIMARY KEY); INSERT B(k) VALUES(10)");
            let engine = Engine::new(Instance::in_memory().unwrap());
            let mut s = engine.open_session("master", "sa").unwrap();
            s.execute_batch(&ddl).unwrap();
            engine.instance().set_wal_archive_dir(Some(dir.clone())).unwrap();
            if mode == "abort" {
                s.execute_batch("SET XACT_ABORT ON").unwrap();
            }
            if mode != "auto" {
                s.execute_batch("BEGIN TRAN").unwrap();
            }
            s.execute_batch("INSERT BULK B(k INT)").unwrap();
            let batch = [3, 10, 20].into_iter().map(|k| vec![SqlValue::Int(k)]).collect();
            let err = s.execute_bulk_rows(&["k".into()], batch).unwrap_err();
            assert_eq!(err.number, 2627);
            match mode {
                "commit" => { s.execute_batch("COMMIT").unwrap(); }
                "rollback" => { s.execute_batch("ROLLBACK").unwrap(); }
                _ => {}
            }
            let log = engine.instance().wal_archiver().entries_after_seq("master", 0).unwrap();
            engine.instance().set_wal_archive_dir(None).unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            let replica = Engine::new(Instance::in_memory().unwrap());
            let mut r = replica.open_session("master", "sa").unwrap();
            r.execute_batch(&ddl).unwrap();
            r.set_replay_mode(true);
            for entry in log {
                r.apply_replay_unit(&entry.sql).unwrap();
            }
            let check = "INSERT B(k) VALUES(99); SELECT k,seq FROM B ORDER BY k";
            let actual = rows(s.execute_batch(check).unwrap());
            assert_eq!(actual.len(), 2);
            assert_eq!(actual[1][1], SqlValue::Int(1 + step * 3));
            assert_eq!(rows(r.execute_batch(check).unwrap()), actual, "{step} {mode}");
        }
    }
}

#[test]
fn typed_defaults_survive_reopen_and_failed_bulk_does_not_store_invalid_cells() {
    let dir = std::env::temp_dir().join(format!("pql_bulk_defaults_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(
            "CREATE TABLE Payload(id int PRIMARY KEY,
            amount decimal(24,6) DEFAULT 9007199254740993.123456,
            label char(5) DEFAULT 'a', payload binary(4) DEFAULT 0x1234,
            qty tinyint NULL CONSTRAINT qty_default DEFAULT 256)",
        )
        .unwrap();
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("INSERT BULK Payload(id int, qty tinyint)")
            .unwrap();
        let columns = ["id".to_owned(), "qty".to_owned()];
        let input = vec![
            vec![SqlValue::Int(1), SqlValue::TinyInt(7)],
            vec![SqlValue::Int(2), SqlValue::Null],
        ];
        assert_eq!(
            s.execute_bulk_rows(&columns, input.clone())
                .unwrap_err()
                .number,
            220
        );
        assert!(rows(s.execute_batch("SELECT id FROM Payload").unwrap()).is_empty());
        s.execute_batch("INSERT BULK Payload(id int, qty tinyint) WITH (KEEP_NULLS)")
            .unwrap();
        assert_eq!(s.execute_bulk_rows(&columns, input).unwrap(), 2);
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        let stored = rows(
            s.execute_batch("SELECT id,amount,label,payload,qty FROM Payload ORDER BY id")
                .unwrap(),
        );
        let amount = pockettsql_types::SqlDecimal::parse("9007199254740993.123456").unwrap();
        let expected = |id, qty| {
            vec![
                SqlValue::Int(id),
                SqlValue::Decimal(amount),
                SqlValue::String("a    ".into()),
                SqlValue::Binary(vec![0x12, 0x34, 0, 0]),
                qty,
            ]
        };
        assert_eq!(
            stored,
            vec![
                expected(1, SqlValue::TinyInt(7)),
                expected(2, SqlValue::Null)
            ]
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}
