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
cargo test -p pockettsql-server --test scalar_matrix
```

Scenarios outside the selected compatibility range are skipped. Results
compare flattened, trimmed display strings in row order. They cannot
distinguish SQL NULL from the literal string NULL or verify result-set
boundaries, type metadata, transaction timing or concurrent lock behavior.
The error suite compares error number, severity, state and English message.

## Scalar boundary sweeps

`scalar_matrix` checks all 1,000 millisecond inputs within one second of
`DATETIME`, decimal and temporal storage widths, binary integer casts,
integer averages, mixed string/integer comparisons and substring ranges.
It also inspects the result column types and actual NULL values of aggregates
over an empty table. The matrix runs in the local engine. It does not use
a TDS client or a live reference server.

## Check identity allocation after rollback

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

Expect 2. The first insert consumed 1 even though the row was rolled back. Never assume that
IDs are contiguous or that a rolled-back number will be reused.

### Identity and retry boundaries

Run `cargo test --locked -p pockettsql-server --test behavior_boundaries`
to exercise the following cases on in-memory PocketTSQL sessions.

- Dropping a session with two uncommitted inserts discards both rows. The next session gets ID 3.
- Two single-row duplicate key failures after ID 1 consume IDs 2 and 3, including when the second attempt is rolled back.
- A competing insert rejected with `SET LOCK_TIMEOUT 0` reports 1222. After the first writer rolls back, the retry gets ID 2.
- An empty `INSERT ... SELECT` leaves `SCOPE_IDENTITY()` unchanged even if the previous write used another table.

These checks use permanent tables with an `INT IDENTITY(1,1) PRIMARY KEY`.
The duplicate key case covers an implicit identity and a secondary unique key
on a table without triggers. Verify multi-row failures, custom increments,
and concurrent allocation during rollback against your SQL Server target.
The disconnect test drops an engine session. It does not simulate a process crash.
