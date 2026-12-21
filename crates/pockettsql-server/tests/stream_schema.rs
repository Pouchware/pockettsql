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
