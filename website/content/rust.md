Use the local PocketTSQL crate to try the engine in a separate Rust application. The engine runs in your process and needs no TCP port. Use the [server](/docs/server/) when testing a SQL Server driver.

## Create a sibling project

Run these commands from the parent of your PocketTSQL checkout. Both folders must be siblings.

```bash
cargo new query-check
cd query-check
cargo add --path ../pockettsql/crates/pockettsql
```

## Run a batch

Replace `src/main.rs` with the following and run `cargo run`.

```rust
use pockettsql::{Engine, Instance};

fn main() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let result = session.execute_batch("SELECT 42 AS answer").unwrap();
    println!("{result:?}");
}
```

The result includes 42. Pin the checkout to a commit in CI. Local path dependencies follow edits in the sibling repository. For an example inside the workspace, see [Embed in Rust](/docs/embedded/).
