use pockettsql_catalog::Instance;
use pockettsql_engine::Session;
use pockettsql_types::{ExecOutput, SqlValue};

fn query_strings(s: &mut Session, sql: &str) -> Vec<String> {
    let outs = s.execute_batch(sql).unwrap();
    let mut rows = Vec::new();
    for out in outs {
        if let ExecOutput::ResultSet(rs) = out {
            for row in rs.rows {
                let line = row
                    .iter()
                    .map(|v| v.to_display_string())
                    .collect::<Vec<_>>()
                    .join("|");
                rows.push(line);
            }
        }
    }
    rows
}

#[test]
fn insert_bulk_fire_triggers_after_instead_of_and_rollback() {
    let inst = Instance::in_memory().unwrap();
    let mut s = Session::new(inst, 1, "master", "sa").unwrap();

    s.execute_batch(
        "CREATE TABLE dbo.T (Id INT IDENTITY(10, 2) PRIMARY KEY, Code NVARCHAR(20) NOT NULL, Tag NVARCHAR(20) NOT NULL DEFAULT N'def');
         CREATE TABLE dbo.Audit (RowCnt INT, InsertedId INT, Code NVARCHAR(20), Tag NVARCHAR(20));",
    )
    .unwrap();
    s.execute_batch(
        "CREATE TRIGGER dbo.TR_T ON dbo.T AFTER INSERT AS
         BEGIN
             DECLARE @rc INT = @@ROWCOUNT;
             IF EXISTS (SELECT 1 FROM inserted WHERE Code = N'ABORT')
             BEGIN
                 ROLLBACK TRANSACTION;
                 RETURN;
             END
             INSERT INTO dbo.Audit (RowCnt, InsertedId, Code, Tag)
             SELECT @rc, Id, Code, Tag FROM inserted;
         END;",
    )
    .unwrap();

    // 1. Without FIRE_TRIGGERS: trigger must NOT run
    s.execute_batch("INSERT BULK dbo.T (Code NVARCHAR(20))").unwrap();
    let count = s
        .execute_bulk_rows(&["Code".into()], vec![vec![SqlValue::String("NO_TRIG".into())]])
        .unwrap();
    assert_eq!(count, 1);
    assert!(query_strings(&mut s, "SELECT * FROM dbo.Audit").is_empty());

    // 2. With FIRE_TRIGGERS: trigger fires with generated identity + default + @@ROWCOUNT=2
    s.execute_batch("INSERT BULK dbo.T (Code NVARCHAR(20)) WITH (FIRE_TRIGGERS)")
        .unwrap();
    let count = s
        .execute_bulk_rows(
            &["Code".into()],
            vec![
                vec![SqlValue::String("A".into())],
                vec![SqlValue::String("B".into())],
            ],
        )
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(
        query_strings(&mut s, "SELECT RowCnt, InsertedId, Code, Tag FROM dbo.Audit ORDER BY InsertedId"),
        vec!["2|12|A|def", "2|14|B|def"]
    );

    // 3. With FIRE_TRIGGERS and trigger calling ROLLBACK TRANSACTION: error 3609 and atomic rollback
    s.execute_batch("INSERT BULK dbo.T (Code NVARCHAR(20)) WITH (FIRE_TRIGGERS)")
        .unwrap();
    let err = s
        .execute_bulk_rows(
            &["Code".into()],
            vec![
                vec![SqlValue::String("OK_BEFORE".into())],
                vec![SqlValue::String("ABORT".into())],
            ],
        )
        .unwrap_err();
    assert_eq!(err.number, 3609);
    assert_eq!(
        query_strings(&mut s, "SELECT Code FROM dbo.T ORDER BY Id"),
        vec!["NO_TRIG", "A", "B"]
    );

    // 4. INSTEAD OF INSERT with FIRE_TRIGGERS
    s.execute_batch(
        "CREATE TABLE dbo.BaseI (Id INT PRIMARY KEY, Val NVARCHAR(20));
         CREATE TABLE dbo.RedirI (Id INT PRIMARY KEY, Val NVARCHAR(20));",
    )
    .unwrap();
    s.execute_batch(
        "CREATE TRIGGER dbo.TR_Instead ON dbo.BaseI INSTEAD OF INSERT AS
         BEGIN
             INSERT INTO dbo.RedirI (Id, Val) SELECT Id, N'R:' + Val FROM inserted;
         END;",
    )
    .unwrap();
    s.execute_batch("INSERT BULK dbo.BaseI (Id INT, Val NVARCHAR(20)) WITH (FIRE_TRIGGERS)")
        .unwrap();
    let count = s
        .execute_bulk_rows(
            &["Id".into(), "Val".into()],
            vec![
                vec![SqlValue::Int(1), SqlValue::String("one".into())],
                vec![SqlValue::Int(2), SqlValue::String("two".into())],
            ],
        )
        .unwrap();
    assert_eq!(count, 2);
    assert!(query_strings(&mut s, "SELECT * FROM dbo.BaseI").is_empty());
    assert_eq!(
        query_strings(&mut s, "SELECT Id, Val FROM dbo.RedirI ORDER BY Id"),
        vec!["1|R:one", "2|R:two"]
    );
}
