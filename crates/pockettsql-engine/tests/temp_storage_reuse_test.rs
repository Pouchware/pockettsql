//! Sessions of one thread take turns on a SQLite connection. Nothing of an
//! earlier session may be left on it.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, clear_shard_conn_pool, set_shard_conn_pool_enabled};

const INSERT: &str = "DECLARE @out TABLE(id int);
    INSERT dbo.orders(amount) OUTPUT INSERTED.id INTO @out VALUES (7);
    SELECT id FROM @out";

/// What a session does before it goes away.
const ENDINGS: &[(&str, &[&str])] = &[
    ("no transaction", &[INSERT]),
    ("commit", &["BEGIN TRAN", INSERT, "COMMIT"]),
    ("rollback", &["BEGIN TRAN", INSERT, "ROLLBACK"]),
    ("rollback after two batches", &["BEGIN TRAN", INSERT, INSERT, "ROLLBACK"]),
    ("rollback in the batch", &["DECLARE @a TABLE(v int); BEGIN TRAN; INSERT @a VALUES (1); INSERT dbo.orders(amount) VALUES (1); ROLLBACK; SELECT v FROM @a"]),
    ("rollback to a mark", &["BEGIN TRAN; INSERT dbo.orders(amount) VALUES (1)", "SAVE TRAN mark", INSERT, "ROLLBACK TRAN mark", "COMMIT"]),
    ("rollback to a mark, then all", &["BEGIN TRAN; INSERT dbo.orders(amount) VALUES (1)", "SAVE TRAN mark", INSERT, "ROLLBACK TRAN mark", "ROLLBACK"]),
    ("rollback of dynamic SQL", &["BEGIN TRAN", "EXEC('DECLARE @a TABLE(v int); INSERT @a VALUES (1); INSERT dbo.orders(amount) SELECT v FROM @a')", "ROLLBACK"]),
    ("rollback of a procedure", &["BEGIN TRAN", "EXEC dbo.place", "ROLLBACK"]),
    ("rollback of a temporary table", &["BEGIN TRAN", "CREATE TABLE #t(v int); INSERT #t VALUES (1); INSERT dbo.orders(amount) SELECT v FROM #t; DROP TABLE #t", "ROLLBACK"]),
    ("disconnect", &["BEGIN TRAN", INSERT]),
    ("error", &["BEGIN TRAN", "DECLARE @out TABLE(id int); INSERT dbo.orders(amount) OUTPUT INSERTED.id INTO @out VALUES (NULL)", "ROLLBACK"]),
];

#[test]
fn table_variables_do_not_outlive_their_session() {
    let dir = std::env::temp_dir().join(format!("pt-temp-reuse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = Engine::new(Instance::open_dir(&dir).unwrap());
    set_shard_conn_pool_enabled(true);
    let mut setup = engine.open_session("master", "sa").unwrap();
    setup.attach_shard_conn().unwrap();
    setup.execute_batch("CREATE TABLE dbo.orders(id int IDENTITY PRIMARY KEY, amount int NOT NULL)").unwrap();
    setup.execute_batch("CREATE PROCEDURE dbo.place AS DECLARE @a TABLE(v int); INSERT @a VALUES (1); INSERT dbo.orders(amount) SELECT v FROM @a").unwrap();
    drop(setup);

    let mut wrong = Vec::new();
    for (name, batches) in ENDINGS {
        clear_shard_conn_pool();
        let mut first = engine.open_session("master", "sa").unwrap();
        first.attach_shard_conn().unwrap();
        for batch in *batches {
            let _ = first.execute_batch(batch);
        }
        drop(first);
        // The numbers of temporary tables start again with every session.
        let mut second = engine.open_session("master", "sa").unwrap();
        second.attach_shard_conn().unwrap();
        for batch in [INSERT, "DECLARE @a TABLE(v int); INSERT @a VALUES (1); SELECT v FROM @a"] {
            if let Err(error) = second.execute_batch(batch) {
                wrong.push(format!("{name}: {error}"));
            }
        }
    }
    clear_shard_conn_pool();
    set_shard_conn_pool_enabled(false);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
