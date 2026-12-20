# Testing PocketTSQL

Run each command from the repository root. The client suites require their respective SDKs. Local fixtures run without SQL Server. Live comparisons require a disposable SQL Server instance and sqlcmd. See the [CI workflow](../.github/workflows/ci.yml) for setup.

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
MSSQL_ORACLE_REQUIRED=1 MSSQL_ORACLE_ADDR='127.0.0.1,11434' MSSQL_ORACLE_PASSWORD='OraclePass!2026' \
  cargo test -p pockettsql-server --test differential_oracle -- --nocapture

# Adapted Upstream Babelfish Test Suites (ODBC + 40-suite baseline smoke + full 1,465-suite baseline check)
cargo test -p pockettsql-server --test babelfish_odbc_suite_test
cargo test -p pockettsql-server --test babelfish_upstream_suite_test -- --nocapture
BABELFISH_FULL=1 BABELFISH_REPORT=1 cargo test --release -p pockettsql-server --test babelfish_upstream_suite_test -- --nocapture
```

## Reading a compatibility result

The two modes answer different questions. A **local fixtures only** run compares
PocketTSQL with checked-in expected results. A **live SQL Server** run also
executes matching cases on SQL Server. Use a disposable instance with no real
data. The harness creates and drops databases, and failures may leave test
databases behind. The manual and scheduled CI jobs keep separate logs for
SQL Server 2022 (160) and 2025 (170). A missing log is not evidence of parity.

```bash
MSSQL_ORACLE_VERSION=2022 MSSQL_ORACLE_COMPAT=160 cargo test -p pockettsql-server --test differential_oracle -- --nocapture
MSSQL_ORACLE_VERSION=2025 MSSQL_ORACLE_COMPAT=170 cargo test -p pockettsql-server --test differential_oracle -- --nocapture
cargo test -p pockettsql-server --test behavior_boundaries
```

Scenarios outside the selected compatibility range are skipped. Results
compare flattened, trimmed display strings in row order. They cannot
distinguish SQL NULL from the literal string NULL or verify result-set
boundaries, type metadata, transaction timing or concurrent lock behavior.
The error suite compares error number, severity, state and English message.

## Reproduce the identity difference

Run once in a fresh test database on each engine.

```sql
CREATE TABLE IdentityProbe (id INT IDENTITY(1,1) PRIMARY KEY, v INT);
BEGIN TRANSACTION;
INSERT INTO IdentityProbe(v) VALUES (1);
ROLLBACK;
INSERT INTO IdentityProbe(v) VALUES (2);
SELECT id FROM IdentityProbe;
DROP TABLE IdentityProbe;
```

The local PocketTSQL reproduction returned 1. SQL Server's documented
identity behavior gives 2 in this isolated example. Never assume that
IDs are contiguous or that a rolled-back number will be reused.
