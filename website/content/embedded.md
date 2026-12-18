An embedded application owns the database instance. It can execute T-SQL directly without running the TDS listener.

## Create an example

From a checkout of the repository, create `crates/pockettsql-engine/examples/hello.rs` with the following code.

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

## Run the query

```bash
cargo run --locked -p pockettsql-engine --example hello
```

The output contains the integer 42. Keep the instance alive to preserve its data and reuse the session for session-scoped state. Handle errors in application code instead of using the example’s `unwrap()` calls.

For examples covering transactions, stored procedures and decimal values, see the [engine integration tests](https://github.com/PocketTSQL/pockettsql/blob/main/crates/pockettsql-engine/tests/engine_core_test.rs).
