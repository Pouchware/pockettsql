# Testing PocketTSQL

Run each command from the repository root. The client suites require their respective SDKs. The differential tests also require a running SQL Server instance. See the [CI workflow](../.github/workflows/ci.yml) for setup.

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --test-threads=1
cargo build --release --bin pockettsql-server --bin pockettsql-migrate
cargo build --bin pockettsql-server --bin pockettsql-migrate

# .NET 10 (SqlClient, TDS 8.0, Always Encrypted, Dapper, EF Core 10 + IMigrator, Raft HA)
(cd tests/dotnet-compat && dotnet test DotnetCompat.csproj -p:UseMicrosoftTestingPlatformRunner=false --verbosity normal)

# Node.js (mssql / tedious)
(cd tests/node-compat && pnpm install && node --test)

# Go (go-mssqldb)
(cd tests/go-compat && go test -count=1 -v ./...)

# Differential Oracle vs Microsoft SQL Server 2022
MSSQL_ORACLE_ADDR='127.0.0.1,11434' MSSQL_ORACLE_PASSWORD='OraclePass!2026' \
  cargo test -p pockettsql-server --test differential_oracle -- --nocapture

# Adapted Upstream Babelfish Test Suites (ODBC + 40-suite baseline smoke + full 1,465-suite baseline check)
cargo test -p pockettsql-server --test babelfish_odbc_suite_test
cargo test -p pockettsql-server --test babelfish_upstream_suite_test -- --nocapture
BABELFISH_FULL=1 BABELFISH_REPORT=1 cargo test --release -p pockettsql-server --test babelfish_upstream_suite_test -- --nocapture
```
