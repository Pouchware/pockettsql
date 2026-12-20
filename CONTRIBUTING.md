# Contributing to PocketTSQL

A small SQL batch that demonstrates a difference from SQL Server is a useful
contribution on its own. Use the [compatibility report](https://github.com/PocketTSQL/pockettsql/issues/new?template=compatibility.yml)
and include both results when possible. For sensitive issues, follow [SECURITY.md](SECURITY.md).

## Working on a change

1. Build from a clean checkout using stable Rust and run the [Quick Start](README.md#quick-start).
2. Find the relevant crate in the [architecture guide](ARCHITECTURE.md).
   For a bug, add a regression test that fails on the original revision.
3. Keep the patch focused. Avoid reformatting unrelated code. For a wire protocol
   change, exercise the affected driver in the [client suites](docs/testing.md).
4. Run the checks below from the repository root. List the checks you ran and
   any you skipped in the pull request.

```sh
cargo build --locked --bin pockettsql-server --bin pockettsql-migrate
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace -- --test-threads=1
```

For a performance change, include the workload, hardware, concurrency, durability
settings and before/after measurements. The [performance guide](docs/performance.md)
describes the benchmark setup. Use synthetic examples and remove all credentials
and customer data from logs and test fixtures.
