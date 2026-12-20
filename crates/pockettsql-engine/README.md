# pockettsql-engine

Execute T-SQL batches in process with a SQLite-backed Rust database engine.

For a local database, create a catalog instance and open a session. Use matching versions of both crates.

```rust
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;

fn main() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(instance);
    let mut session = engine.open_session("master", "sa").unwrap();
    let results = session.execute_batch("SELECT 42 AS answer").unwrap();
    println!("{results:?}");
}
```

```rust
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;

fn main() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(instance);
    let mut session = engine.open_session("master", "sa").unwrap();
    let results = session.execute_batch("SELECT 42 AS answer").unwrap();
    println!("{results:?}");
}
```

[Documentation](https://pockettsql.com/docs/embedded/) · [Compatibility](https://pockettsql.com/docs/compatibility/) · [Source](https://github.com/Pouchware/pockettsql)

Licensed under MIT or Apache-2.0, at your option.
