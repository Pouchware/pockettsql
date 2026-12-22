//! Where an error stops, and what the client learns about its place.
//! The expectations are measurements of SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlError};

/// Rows as text, and errors and messages as `number@line:procedure`.
fn run(sql: &str) -> Vec<String> {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let outputs = session.execute_batch_stream(sql);
    let place = |error: &SqlError| format!(
        "{}@{}:{}", error.number, error.shown_line(), error.procedure.as_deref().unwrap_or("-"));
    outputs.iter().flat_map(|output| match output {
        ExecOutput::ResultSet(set) => set.rows.iter()
            .map(|row| row.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(",")).collect(),
        ExecOutput::Error(error) => vec![place(error)],
        ExecOutput::Message(message) => vec![format!("info {}", place(message))],
        _ => vec![],
    }).collect()
}

#[test]
fn a_compile_error_ends_only_its_scope() {
    assert_eq!(run("EXEC('SELECT 1;\nSELECT * FROM nosuch; SELECT 2');\nSELECT @@ERROR"), ["1", "208@2:-", "208"]);
    assert_eq!(run("SELECT 1;\nSELECT * FROM nosuch;\nSELECT 2"), ["1", "208@2:-"]);
    assert_eq!(run("SET XACT_ABORT ON; EXEC('SELECT * FROM nosuch'); SELECT 3"), ["208@1:-"]);
    assert_eq!(run("EXEC('SELECT CAST(''x'' AS INT)'); SELECT 3"), ["245@1:-"]);
}

#[test]
fn messages_have_a_place() {
    assert_eq!(run("EXEC('CREATE PROCEDURE dbo.p AS\nPRINT 1\nRAISERROR(''x'', 5, 1)');\nEXEC dbo.p\nPRINT 2"),
        ["info 0@2:dbo.p", "info 50000@3:dbo.p", "info 0@5:-"]);
}

#[test]
fn at_error_survives_return_and_empty_text() {
    assert_eq!(run("EXEC('SELECT 1/0; RETURN'); SELECT @@ERROR"), ["8134@1:-", "8134"]);
    assert_eq!(run("RAISERROR('x', 16, 1); EXEC(''); SELECT @@ERROR"), ["50000@1:-", "50000"]);
    assert_eq!(run("RAISERROR('x', 5, 1) WITH SETERROR; SELECT @@ERROR"), ["info 50000@1:-", "50000"]);
}
