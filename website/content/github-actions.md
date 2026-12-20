## Install the release tools

After the first public release, use this step in an existing job to add both executables to the runner's PATH. The action checks the archive against the release's SHA256SUMS before extracting it. It does not start a database. Use Linux x64 or ARM64, macOS ARM64, or Windows x64 on GitHub-hosted runners.

```yaml
steps:
  - uses: Pouchware/pockettsql@v0.1.0
  - run: pockettsql-server --version
```

For a source build before publication, use the workflow below.

The example runs the existing [Go driver suite](https://github.com/Pouchware/pockettsql/tree/main/tests/go-compat) on a Linux runner. Each job builds its own binary. The test fixture picks a port, launches the server and waits for a connection.

## Run the suite in a fork

Save this workflow in `.github/workflows/tds-smoke.yml` in a PocketTSQL fork. Start it from the Actions tab on the default branch.

```yaml
name: TDS smoke test
on: workflow_dispatch
permissions:
  contents: read
jobs:
  driver:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
      - uses: actions/setup-go@v5
        with:
          go-version-file: tests/go-compat/go.mod
          cache-dependency-path: tests/go-compat/go.sum
      - run: cargo build --locked --bin pockettsql-server
      - run: go test -count=1 -v ./...
        working-directory: tests/go-compat
```

## Adapt it to your repository

Check out PocketTSQL in a separate directory at a reviewed commit. Build from that directory and point your fixture at its `target/debug/pockettsql-server`. Use a fresh in-memory process per worker and stop it in teardown. Keep a [SQL Server validation job](/compare/sql-server/) for queries that depend on the production engine.
