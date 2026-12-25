//! Whole sessions with the answers of SQL Server 2022. Each line of a file in
//! `recorded` has a batch and its answer. The answer is null where the
//! difference is described in docs/correctness.md. Such a batch only runs.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlError};

fn message(kind: &str, e: &SqlError, lines: &mut Vec<String>) {
    lines.push(format!("{kind} {}/{}/{} {}", e.number, e.severity, e.state, e.message));
    if let Some(next) = &e.trailing_info {
        message(if next.severity > 10 { "ERR" } else { "INFO" }, next, lines);
    }
}

/// Names that the server generates end with a random number.
fn without_numbers(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("__") {
        let (before, after) = rest.split_at(at + 2);
        out.push_str(before);
        let digits = after.bytes().take_while(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b)).count();
        if (8..=16).contains(&digits) {
            out.push('X');
            rest = &after[digits..];
        } else {
            rest = after;
        }
    }
    (out + rest).replace("gold_1", "gold_N")
}

fn answer(s: &mut Session, sql: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for output in s.execute_batch_stream(sql) {
        match output {
            ExecOutput::ResultSet(r) | ExecOutput::Unfinished(r) => lines.extend(r.rows.iter().map(|row| format!("ROW {}",
                row.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(" | ")))),
            ExecOutput::RowCount { count, .. } => lines.push(format!("DONE {count}")),
            ExecOutput::Message(e) => message("INFO", &e, &mut lines),
            ExecOutput::Error(e) => message("ERR", &e, &mut lines),
            _ => {}
        }
    }
    // The server adds this message when it sends the error to the client.
    lines.retain(|line| !line.starts_with("INFO 3621/"));
    lines.iter().map(|line| without_numbers(line)).collect()
}

/// Nested modules need the stack that a connection of the server has.
fn replay(text: &'static str) {
    let run = std::thread::Builder::new().stack_size(64 << 20).spawn(move || replay_all(text)).unwrap();
    if let Err(panic) = run.join() {
        std::panic::resume_unwind(panic);
    }
}

/// Run each session in a database of its own.
fn replay_all(text: &str) {
    let (mut session, mut set, mut step, mut wrong) = (None, String::new(), 0, Vec::new());
    for line in text.lines() {
        let line: serde_json::Value = serde_json::from_str(line).unwrap();
        if let Some(name) = line.get("set") {
            let engine = Engine::new(Instance::in_memory().unwrap());
            engine.open_session("master", "sa").unwrap().execute_batch("CREATE DATABASE gold_1").unwrap();
            session = Some(engine.open_session("gold_1", "sa").unwrap());
            (set, step) = (name.as_str().unwrap().to_owned(), 0);
            continue;
        }
        let sql = line[0].as_str().unwrap();
        let found = answer(session.as_mut().unwrap(), sql);
        if let Some(expected) = line[1].as_array() {
            let expected: Vec<&str> = expected.iter().map(|l| l.as_str().unwrap()).collect();
            if found != expected {
                wrong.push(format!("{set} {step}: {sql}\n  server {expected:?}\n  here   {found:?}"));
            }
        }
        step += 1;
    }
    assert!(wrong.is_empty(), "{} differences\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn change_tracking() {
    replay(include_str!("recorded/change_tracking.jsonl"));
}

#[test]
fn temporary_tables_of_all_sessions() {
    replay(include_str!("recorded/global_temporary_tables.jsonl"));
}

#[test]
fn foreign_keys_of_binary_columns() {
    replay(include_str!("recorded/binary_foreign_keys.jsonl"));
}

#[test]
fn database_options() {
    replay(include_str!("recorded/database_options.jsonl"));
}

#[test]
fn extended_properties() {
    replay(include_str!("recorded/extended_properties.jsonl"));
}

#[test]
fn recursive_triggers() {
    replay(include_str!("recorded/recursive_triggers.jsonl"));
}

#[test]
fn rows_that_exchange_their_keys() {
    replay(include_str!("recorded/swapped_keys.jsonl"));
}
