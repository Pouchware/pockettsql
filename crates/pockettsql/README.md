# PocketTSQL

Run T-SQL in a Rust process with SQLite storage. The following example creates a fresh in-memory instance, opens a session and checks the result of a batch.

```rust
use pockettsql::{Engine, ExecOutput, Instance};

let engine = Engine::new(Instance::in_memory().unwrap());
let mut session = engine.open_session("master", "sa").unwrap();
let outputs = session.execute_batch("SELECT 42 AS answer").unwrap();
let rows = outputs.iter().find_map(|output| match output {
    ExecOutput::ResultSet(result) => Some(&result.rows),
    _ => None,
}).unwrap();
assert_eq!(rows[0][0].to_display_string(), "42");
```

Keep the engine alive between sessions to share the same instance. Use [the standalone server](https://pockettsql.com/docs/quick-start/) for clients that connect over TDS.

[Documentation](https://pockettsql.com/docs/rust/) · [Compatibility](https://pockettsql.com/docs/compatibility/) · [Source](https://github.com/Pouchware/pockettsql)

Licensed under MIT or Apache-2.0, at your option.
