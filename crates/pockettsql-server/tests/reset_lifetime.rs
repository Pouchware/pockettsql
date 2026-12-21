use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlValue};

fn scalar(out: Vec<ExecOutput>) -> SqlValue {
    out.into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs.rows[0][0].clone()),
            _ => None,
        })
        .unwrap()
}

#[test]
fn caught_uncommittable_transaction_is_rolled_back_before_reuse() {
    let e = Engine::new(Instance::in_memory().unwrap());
    let mut s = e.open_session("master", "sa").unwrap();
    let outputs = s.execute_batch_stream(
        "CREATE TABLE TxLog(id INT PRIMARY KEY); SET XACT_ABORT ON;
         BEGIN TRY BEGIN TRAN; INSERT TxLog VALUES(1); SELECT 1/0; END TRY
         BEGIN CATCH SELECT XACT_STATE(); END CATCH",
    );
    assert!(matches!(outputs.last(), Some(ExecOutput::Error(err)) if err.number == 3998));
    let mut sets = outputs.iter().filter_map(|output| match output {
        ExecOutput::ResultSet(rs) => Some(rs),
        _ => None,
    });
    let failed = sets.next().unwrap();
    assert_eq!(failed.columns.len(), 1);
    assert!(failed.rows.is_empty());
    assert_eq!(sets.next().unwrap().rows, vec![vec![SqlValue::SmallInt(-1)]]);
    assert!(sets.next().is_none());
    assert_eq!(s.trancount(), 0);
    s.reset_connection(true).unwrap();
    assert_eq!(s.execute_batch("COMMIT").unwrap_err().number, 3902);
    s.reset_connection(false).unwrap();
    assert_eq!(
        scalar(s.execute_batch("SELECT COUNT(*) FROM TxLog").unwrap()),
        SqlValue::Int(0)
    );
}

#[test]
fn session_locks_are_not_inherited_by_the_next_borrower() {
    let e = Engine::new(Instance::in_memory().unwrap());
    let mut s = e.open_session("master", "sa").unwrap();
    let mut other = e.open_session("master", "sa").unwrap();
    let check = "SELECT APPLOCK_TEST(N'public',N'reset_probe',N'Exclusive',N'Session')";
    for skip in [false, true] {
        s.execute_batch("EXEC sp_getapplock @Resource=N'reset_probe',@LockMode=N'Exclusive',@LockOwner=N'Session',@LockTimeout=0").unwrap();
        assert_eq!(
            scalar(other.execute_batch(check).unwrap())
                .as_i64()
                .unwrap(),
            Some(0)
        );
        s.reset_connection(skip).unwrap();
        assert_eq!(
            scalar(other.execute_batch(check).unwrap())
                .as_i64()
                .unwrap(),
            Some(1)
        );
    }
}

#[test]
fn repeated_cross_database_reads_after_pool_reset() {
    let e = Engine::new(Instance::in_memory().unwrap());
    let mut s = e.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE DATABASE ReadSource; USE ReadSource; CREATE TABLE Items(id INT); INSERT Items VALUES(7); USE master").unwrap();
    for _ in 0..3 {
        assert_eq!(
            scalar(
                s.execute_batch("SELECT id FROM ReadSource.dbo.Items")
                    .unwrap()
            ),
            SqlValue::Int(7)
        );
        s.reset_connection(false).unwrap();
    }
}

#[test]
fn retained_transaction_rollback_cannot_restore_previous_session_temps() {
    let e = Engine::new(Instance::in_memory().unwrap());
    let mut s = e.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE #secret(id INT); INSERT #secret VALUES(42);
        BEGIN TRAN; SAVE TRAN before_drop; DROP TABLE #secret;",
    )
    .unwrap();
    s.reset_connection(true).unwrap();
    s.execute_batch("ROLLBACK TRAN before_drop").unwrap();
    assert_eq!(
        s.execute_batch("SELECT id FROM #secret")
            .unwrap_err()
            .number,
        208
    );
    s.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        s.execute_batch("SELECT id FROM #secret")
            .unwrap_err()
            .number,
        208
    );
    s.execute_batch("CREATE TABLE #secret(id INT)").unwrap();
    assert_eq!(
        scalar(s.execute_batch("SELECT COUNT(*) FROM #secret").unwrap()),
        SqlValue::Int(0)
    );
}

#[test]
fn retained_transaction_keeps_its_application_lock_until_rollback() {
    let e = Engine::new(Instance::in_memory().unwrap());
    let mut s = e.open_session("master", "sa").unwrap();
    let mut other = e.open_session("master", "sa").unwrap();
    let check = "SELECT APPLOCK_TEST(N'public',N'tx_probe',N'Exclusive',N'Session')";
    s.execute_batch("BEGIN TRAN; EXEC sp_getapplock @Resource=N'tx_probe',@LockMode=N'Exclusive',@LockOwner=N'Transaction',@LockTimeout=0").unwrap();
    s.reset_connection(true).unwrap();
    assert_eq!(
        scalar(other.execute_batch(check).unwrap())
            .as_i64()
            .unwrap(),
        Some(0)
    );
    s.rollback_tx(None).unwrap();
    assert_eq!(
        scalar(other.execute_batch(check).unwrap())
            .as_i64()
            .unwrap(),
        Some(1)
    );
}
