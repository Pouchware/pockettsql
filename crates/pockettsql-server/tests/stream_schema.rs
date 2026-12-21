use pockettsql_catalog::Instance;
use pockettsql_engine::{CompiledRowSink, Engine, FastCellRef, Session};
use pockettsql_types::ColumnMeta;

struct ChangeDuringRead<'a> {
    ddl: &'a mut Session,
    rows: usize,
    abort: bool,
}

impl CompiledRowSink for ChangeDuringRead<'_> {
    fn on_columns(&mut self, _: &[ColumnMeta]) {}
    fn on_row_start(&mut self) {
        if self.rows == 0 {
            let error = self
                .ddl
                .execute_batch("ALTER TABLE dbo.SourceRows ADD extra int NULL")
                .expect_err("schema changed during a live read");
            assert_eq!((error.number, error.state), (1222, 56), "{error:?}");
        }
        self.rows += 1;
    }
    fn on_cell(&mut self, _: &ColumnMeta, _: FastCellRef<'_>) {}
    fn should_abort(&self) -> bool {
        self.abort && self.rows > 0
    }
}

#[test]
fn live_read_protects_schema_until_completion_or_abort() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut reader = engine.open_session("master", "sa").unwrap();
    let mut ddl = engine.open_session("master", "sa").unwrap();
    ddl.execute_batch("SET LOCK_TIMEOUT 0; CREATE TABLE dbo.SourceRows(k int); INSERT dbo.SourceRows VALUES(1),(2)").unwrap();
    for abort in [false, true] {
        let mut sink = ChangeDuringRead {
            ddl: &mut ddl,
            rows: 0,
            abort,
        };
        let result = reader
            .execute_compiled_select_streaming(
                "SELECT k FROM dbo.SourceRows",
                "",
                &[],
                false,
                &mut sink,
            )
            .unwrap();
        assert_eq!(result, (!abort).then_some(2));
        assert_eq!(sink.rows, if abort { 1 } else { 2 });
    }
    ddl.execute_batch("ALTER TABLE dbo.SourceRows ADD extra int NULL")
        .unwrap();
}

#[test]
fn pending_attention_survives_dispatch_and_expires_with_the_request() {
    use std::sync::atomic::Ordering;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session
        .execute_batch("CREATE TABLE t(k int primary key)")
        .unwrap();
    let (_, cancel) = session.interrupt_handle();
    cancel.store(true, Ordering::Release);
    let err = session.execute_batch("INSERT t VALUES (7)").unwrap_err();
    assert!(err.is_attention());
    session.execute_batch("INSERT t VALUES (7)").unwrap();
    cancel.store(true, Ordering::Release);
    let err = session
        .execute_compiled_dml_fast("INSERT t VALUES (8)", "", &[])
        .err()
        .expect("pending cancellation");
    assert!(err.is_attention());
    session.execute_batch("INSERT t VALUES (8)").unwrap();
}

struct Width(usize);

impl CompiledRowSink for Width {
    fn on_columns(&mut self, cols: &[ColumnMeta]) {
        self.0 = cols.len();
    }
    fn on_row_start(&mut self) {}
    fn on_cell(&mut self, _: &ColumnMeta, _: FastCellRef<'_>) {}
}

#[test]
fn retained_disk_snapshot_cannot_outlive_a_schema_change() {
    let dir = std::env::temp_dir().join(format!("pql-snap-schema-{}", std::process::id()));
    let engine = Engine::new(Instance::open_dir(&dir).unwrap());
    let mut reader = engine.open_session("master", "sa").unwrap();
    let mut ddl = engine.open_session("master", "sa").unwrap();
    ddl.execute_batch("CREATE TABLE c(k int NOT NULL, d int NOT NULL); INSERT c VALUES(1,2)").unwrap();
    let sql = "SELECT * FROM c WHERE k=1";
    let mut read = |expected: usize, step: &str| {
        for pass in 0..3 {
            // The server uses buffered execution when no plan is available.
            let mut sink = Width(0);
            let streamed = reader
                .execute_compiled_select_streaming(sql, "", &[], false, &mut sink)
                .unwrap_or_else(|e| panic!("{step}, pass {pass}: {e}"));
            if streamed.is_none() {
                let out = reader.execute_batch(sql).unwrap_or_else(|e| panic!("{step}, pass {pass}: {e}"));
                let pockettsql_types::ExecOutput::ResultSet(rows) = &out[0] else { panic!() };
                sink.0 = rows.columns.len();
            }
            assert_eq!(sink.0, expected, "{step}, pass {pass}");
        }
        assert!(reader.has_read_snapshot(), "{step} did not retain a snapshot");
    };
    read(2, "initial");
    ddl.execute_batch("ALTER TABLE c ADD amount bigint NULL").unwrap();
    ddl.execute_batch("UPDATE c SET amount=4294967297 WHERE k=1").unwrap();
    ddl.execute_batch(sql).unwrap();
    read(3, "add column");
    ddl.execute_batch("ALTER TABLE c DROP COLUMN amount").unwrap();
    read(2, "drop column");
    drop((reader, ddl, engine));
    std::fs::remove_dir_all(dir).unwrap();
}
