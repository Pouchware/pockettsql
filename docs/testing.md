# Testing PocketTSQL

Run each command from the repository root. The client suites require their respective SDKs. Local fixtures run without SQL Server. Live comparisons require a disposable SQL Server instance and sqlcmd. See the [CI workflow](../.github/workflows/ci.yml) for setup.

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --test-threads=1
cargo build --release --bin pockettsql-server --bin pockettsql-migrate
cargo build --bin pockettsql-server --bin pockettsql-migrate

# .NET 10 (SqlClient, TDS 8.0, Always Encrypted, Dapper, EF Core 10 + IMigrator, Raft HA)
(cd tests/dotnet-compat && dotnet test DotnetCompat.csproj -p:UseMicrosoftTestingPlatformRunner=false --verbosity normal)

# .NET 10 Real-World ORM & Migration Compatibility Suite (EF Core 10, Dapper, Scaffolding, Triggers, Temporal, Disk Restart)
# Set MSSQL_ORACLE_TYPED_ADDR / MSSQL_ORACLE_PASSWORD / MSSQL_ORACLE_VERSION=2022 / MSSQL_ORACLE_REQUIRED=1 to compare side-by-side against live SQL Server 2022.
(cd tests/efcore-compat && dotnet test EfCoreCompat.csproj -p:UseMicrosoftTestingPlatformRunner=false --verbosity normal)

# Node.js (mssql / tedious + Prisma, Drizzle, Knex, TypeORM ORM patterns)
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

## Typed driver comparisons, shift reports and reconciliation

The OEE files under `crates/pockettsql-server/tests/corpus/workloads/`
clip machine stops to half-open shift boundaries. The report compares each
stop to the maximum prior end, so nested intervals do not double-count
lost production. A shift with no units has NULL quality. The OEE column
uses ideal seconds for good units divided by planned seconds.

```bash
cargo test --locked -p pockettsql-server --test oee_campaign
cargo build --locked --bin pockettsql-server
(cd tests/dotnet-compat && dotnet test DotnetCompat.csproj --filter FullyQualifiedName~TypedOracleTests)
```

The Rust campaign runs three independent seeds and checks occupancy against
a per-second bitmap. Its failure output includes the seed, trial, pass and
reduced interval set. This test uses local PocketTSQL only.

The typed ledger workload rolls back a posting pair to an explicit savepoint
after an inner COMMIT. It checks transaction state, account balances and
the net total. The decimal campaign runs seeds 6781, 9067 and 12347 across
12 datasets each. Each dataset is ordered by alias, ordinal and expression.
The local model checks ordered rows, duplicate tie breaks, extrema and rank.
With a reference, it also compares typed cells and metadata. A mismatch
prints the seed, trial, query shape and row-reduced SQL. Execution errors
are not yet reduced.

For a live SqlClient comparison, set `MSSQL_ORACLE_TYPED_ADDR` to a disposable
SQL Server endpoint such as `127.0.0.1,11434`, supply `MSSQL_ORACLE_PASSWORD`
through the environment, select `MSSQL_ORACLE_VERSION` (2022 or 2025) and
set `MSSQL_ORACLE_REQUIRED=1`. The test connects as sa, verifies the reference
major version and creates a randomly named database on each server. It
drops both test databases after use. The default local run asserts driver
behavior only. The scheduled matrix requires a reference.

The typed test compares ordered result events, result-set boundaries, actual
NULLs, strings including trailing spaces, decimal limbs, column metadata,
affected rows, rollback effects and a selected error. These checks cover
the included workloads only. The larger sqlcmd corpus still uses display
strings. Keep both reports when investigating regressions.

The typed SqlClient workloads also check prepared parameter rebinding,
signed MONEY and SMALLMONEY boundaries, first-write trigger rollback,
OUTPUT INTO overflow and table state, nested ledger transfers, recursive
BOM inventory, and JSON order allocation against XML receipts. The local
crash fixture kills only its own temporary server and reopens its WAL.
Runs without an external connection establish local regression coverage only.

## Bounded RPC allocation and wire checks

Run the tests serially because allocation measurement includes the Rust
allocator in the test process.

```bash
cargo test --locked -p pockettsql-server --test perf_zero_alloc_test bounded_rpc -- --nocapture --test-threads=1
```

Each case warms the compiled plan 16 times, then measures 1,000 calls.
The row encoder test alternates full, short and empty parameters and checks
the ROW token and all three length-prefixed payloads, including embedded
zeroes and 50 supplementary characters in NVARCHAR(100). The write test
reads all 1,016 rows after measurement. These counters exclude SQLite's
allocator, network transport, client allocations and cold preparation.

The SqlClient rebinding test adds 72 seeded rows per preparation mode.
The independent scope campaign runs 32 query trees per seed and removes
layers while retaining the failure category. Replay a reported seed by
running the corresponding NestedScopeCampaign theory case. The local
integer model checks values. Only the live run compares SQL Server metadata.

### Temporal, numeric and catalog checks

`TemporalWireScales` checks declared scales 0 through 7 and DATETIMEOFFSET
parameters crossing date boundaries. `DecimalRpcBoundaries` uses SqlDecimal
limbs, sign and scale for 42 signed extremes at seven precisions.
`OrderedWorkloads` creates distinct tables with potentially colliding
physical names. It prepares a temporary object lookup, drops and recreates
the table, rolls back to a savepoint and then rolls back the transaction.
It checks identity within each session because two servers may choose
different object IDs. The optional Microsoft reference run uses an isolated
database for these DDL cases.
