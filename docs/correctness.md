# Correctness work log

This is a working audit, not a compatibility certificate. Keep open items until
there is evidence for each execution path. Track live runs separately from
local regression results. See [test commands](testing.md).

## CI acceptance contract

Run the same deterministic test against both engines under equivalent
initial state, driver, profile and session settings. Require its verdict
to agree in both directions. Count a PocketTSQL-only pass and a
PocketTSQL-only failure separately. A test expecting an error can pass
when SQL execution fails. Compare the observed result, diagnostic chain,
transaction state and persisted effects as well as the test verdict.
Neither two unrelated failures nor a missing reference run proves parity.
Equal final values can conceal different semantics. Check contributing
rows, intermediate types and values, and sensitivity to input changes.
Internal algorithms may differ if observable semantics are preserved.

OeeContributions compares the Covered window and final metrics for the
baseline and each single-stop deletion. Both live versions distinguish
a nested stop (intermediate change only) from a stop ending exactly at
shift start (no change). This probes seven removals on one dataset.

NullTransport compares unnamed projections, SQL NULL, empty binary and
literal text that sqlcmd can print for NULL. Compare native SqlClient
fields before using widened display columns in the CLI corpus.
On SQL Server 2022 and 2025, changing the first operand of NULLIF from
1 to CAST(1 AS INT) or 1+0 leaves the value unchanged against 2 but
changes DATALENGTH from 1 to 4. Changing only the second operand from
2 to 1+1 preserves non-nullability. Check both transformations separately.
Constant metadata inference remains partial for non-integer expressions.

Conditional expressions must convert selected values before any parent
operation. ISNULL uses the first typed input as its conversion target.
CASE, IIF and COALESCE use the common branch type. Previously a decimal
projection displayed 1.24 but multiplication by 1000 produced 1239.
Both SQL Server versions returned 1240. NullTransport checks positive
and negative rounding, scale reduction at precision 38, unused invalid
branches and nullable alternatives. ConditionalScaleCampaign generates
one to four conversion layers and compares rendered and amplified
results plus metadata. Seeds 1933, 4583 and 7919 each cover 32 queries per mode.
Each query reads flags 1, 0 and NULL in order. CASE and IIF thus see
true, false and unknown predicates. A second mode varies the first
ISNULL and COALESCE operand and selects the nested expression on NULL.
ConditionalBranchDiagnostics compares 24 active and inactive decimal
conversions, including overflow and malformed text. The binder checks
constant fallback conversions for nullability without raising errors
on inactive branches. Runtime and binding share checked_decimal.
Further work includes session-dependent errors and nonconstant fallbacks.

Variant storage must be selected by the declared SQL type. A user
string matching the storage envelope previously decoded as an integer.
Binary values returned empty bytes or ASCII hex after a cast. NullTransport
now exercises both casts and a temporary table through SqlClient. Compare
DATALENGTH (payload), MaxLength and TotalBytes (including the header)
separately. SQL_VARIANT_PROPERTY returns a variant with a typed property
value. The native reader compares the per-cell SqlClient type and
SqlDecimal words including precision and scale. Canonical date, time,
datetime2 and datetimeoffset payloads must decode to temporal values.
Catalog, RPC and variant property precision now share catalog_precision_scale.
Live checks cover precision, scale and TotalBytes at scales 0 through 7.
Coverage remains partial for legacy datetime, non-default collations,
legacy storage and variant comparisons. VariantComparison checks 28 rows
with 15 queries before and after index creation, including exact values
above 2^53, offsets, family ordering, grouping, joins and membership.
Native planner hashes still erase family information, so variant tables
use the binder. VariantRejection
checks 64 invalid conversions against the full diagnostic sequence and
the row count, plus full-width legal values. Validate declared types even
for NULL, TRY_CONVERT and assignments with no matching rows.

Legacy variant TEXT columns in the main database are upgraded during
catalog initialization. Rebuild the physical table, indexes and nullable
key guards in one transaction. Reject malformed payloads and newly equal
unique keys without dropping rows. Local reopen tests check repeated
initialization and rollback across tables. Encrypted columns and attached
filegroups remain outside this upgrade. Verify restore and migration
of custom storage layouts separately.

VariantUniqueKeys compares diagnostics and row counts after each of 16
inserts into a temporary table on SQL Server 2022 and 2025. Both ordinary
keys and keys containing NULL distinguish a unique index (2601) from
a constraint (2627). DML errors for either include the 3621 termination
notice. The test covers error number, class and state, not message text.

The variant integer comparison shortcut requires two canonical integer
envelopes with values within the declared widths. General decoding is
the fallback. The release variant_keys timing test measured 9–13 ms for
999,900 comparisons versus 186 ms before the shortcut on this host.
A separate loopback SqlClient run on debug binaries used 512 distinct
INT variants, five warmups and 30 timed COUNT(DISTINCT v) queries per
run. Median times in ABBA order were 8.72, 1.06, 1.05 and 7.44 ms.
This compares two versions of the family-aware comparator. It does not
measure native planner fallback costs, mixed keys or release throughput.

The text-to-bit path tests digits for nonzero without an integer width
limit. CAST and typed conversion share this rule. Decimal inputs retain
their source type so fractional numbers and fractional text differ.

## Audit and backlog

| Area | Current evidence and classification | Next verification |
| --- | --- | --- |
| Parameter binding | Partial. Cold and cached invalid numeric RPC cases covered locally. | Compare cold and warm SELECT and DML with the same typed parameters, including failures. |
| Result materialization | Partial. Shared checked numeric decoding for buffered and streaming paths. | Compare wire and embedded values and errors across drivers. |
| Lexer, parser, AST | Implemented, unverified across profiles. | 96 generated local scope checks cover quoted identifiers, comments and alias shadowing. Check rejected syntax and locations. |
| Name resolution, types, catalog | Partial. Branch widening and projection type inference have separate rules. | Compare derived tables, CTEs, views, routines and result metadata. |
| Evaluation and lowering | Partial. Conversion rules live in the binder, engine and catalog. | Trace casts, assignments and mixed numeric expressions including session settings. |
| Plans and rewrites | Implemented, unverified across paths. | Compare repeated executions, plan invalidation, join algorithms, parallelism and NULLs. |
| Enterprise queries | Partial. Shift OEE with clipped overlapping intervals passed 288 local comparisons across three seeds. | Run OEE, ledger, BOM and JSON/XML fulfillment against live SqlClient. Extend inventory valuation, time series and ORM workloads. |
| Storage, transactions and recovery | Partial. Explicit rollback has bounded identity coverage. | Local writer contention, trigger rollback and WAL restart covered in selected cases. Verify cancellation and recovery under concurrent DDL. |
| TDS, clients and errors | Partial. The existing sqlcmd differential harness flattens trimmed display values. | Run the typed matrix against real servers. Check VARCHAR wire metadata and non-ASCII code pages. |
| Feature inventory | Incomplete. | Map advertised claims to tests by version. Identify no-op, stub and unsupported paths. |
| Live oracle | Partial. Live SqlClient baseline on SQL Server 2022 and 2025 below. | Resolve failures on both, then verify other advertised profiles. |

## Decisions

1. A cached plan specializes the shape of a statement. It cannot prove the
   validity of future parameter values. Validate on every execution before
   stepping a statement. A rejected write must leave no effect.
2. SQLite storage classes are transport representations. Use the bound SQL
   type to check each numeric cell before either buffering or encoding it.
   Preserve SQL NULL. Do not manufacture a zero on conversion failure.
3. A local test, a cross-path comparison and a live SQL Server comparison
   are different evidence. Preserve seeds and minimized SQL for mismatches.

4. Normalize set operands before membership tests and infer VALUES types
   across rows before assignment. Apply destination checks by ordinal so
   anonymous and duplicate projections cannot skip validation.
5. Restrict parallel grouping to representable keys and aggregates. Check
   overflow before emitting merged results. Verify worker snapshot consistency
   under concurrent commits and probe extreme rowids.
6. Use UTF-16 units for bounded Unicode parameters, column capacity and
   NCHAR padding. ANSI code pages and session-specific truncation remain open.
7. Defer writes only with proof of literal assignment safety and eligible
   table constraints. Replay the complete queue in a fresh transaction.
   Roll back failed replay before retrying and preserve logical depth.
   Nested BEGIN changes depth only. Explicit savepoints survive inner COMMIT.
8. Attach decimal collation to computed keys before sorting, grouping or
   ranking. Compare MIN and MAX with the same ordering as the window.
9. Publish encryption state after the storage operation succeeds. A failed
   change must not route subsequent user SQL to master. Local fault injection
   checks both catalog copies and the existing connection after error 33111.
   A separate intermittent journal mode lock during a backup test remains
   unexplained. Three subsequent backup and restart runs passed. Investigate
   filegroup atomicity, busy readers, pooled handles and reopen failures.
10. Positioned RPC writes use parameterized DML and OUTPUT. Update the cursor
    image only after checking nested errors and affected rows. Cursor write
    coverage is partial. It requires simple base-table projections with the
    primary key. Unsupported shapes, LOCK, REFRESH and combined operations
    raise PocketTSQL error 50000. A stale image raises 16934. Verify live
    fetch-buffer-relative positioning, cursor visibility after rollback and
    trigger behavior before expanding these claims.

## Advertised feature review

| Feature | Classification | Evidence and gaps |
| --- | --- | --- |
| TDS 7.4 and 8.0 | Partially compatible | Client suites exercise login, RPC and typed rows. Check ANSI code pages, precision and nullability with live servers. |
| Procedures, triggers, TVPs, JSON, XML and windows | Partially compatible | Local fixtures and composed reports. Missing randomized cross-feature and live metadata comparisons. |
| Identity allocation | Partially compatible | Explicit rollback, disconnect and competing writers covered in selected configurations. Check recovery, custom seeds, increments and bulk paths. |
| Nullable unique keys | Partially compatible | Covered on newly created tables. Older schemas require recreation. |
| SQL Server profiles and Azure | Implemented but unverified against live targets | Version-specific fixtures run locally. Azure requires a dedicated reference harness. |
| Columnstore and memory-optimized storage | Known divergent | A columnstore index is an entry of the catalog. SQLite B-trees hold the rows. Native storage semantics are unsupported. |
| CLR and native Windows SSPI | Unsupported | No execution support claimed. |
| Server cursor operations | Partially compatible | See decision 10. |
| Live storage configuration | Partially compatible | File-backed restore tests cover selected transitions. Crash-safe multi-file switching remains open. |

## Local measurements

- The bounded three-parameter RPC test warmed the plan and executed 1,000
  calls. Rust heap allocations fell from 8,000 to zero. SQLite allocations
  are outside that counter. Debug throughput varied from 337k to 620k QPS
  on one thread and 825k to 3.04M on eight. Repeat interleaved release
  benchmarks before drawing throughput conclusions.
- After numeric assignment checks, local fixtures passed 700 cases at
  compatibility 160 (6 skipped) and 705 at 170 (1 skipped). These runs
  preceded the Unicode and transaction changes. Live verification is pending.

## Decision log — statement boundaries and typed transport

- A first write through a trigger could commit its base row before the trigger
  started the underlying transaction. The reproducer changed 10 to 20 and
  rolled back. Only the audit row disappeared. Enter a statement savepoint
  before trigger, OUTPUT, XML modification and INSERT EXEC paths. Preserve
  lazy staging for ordinary eligible assignments.
- Bind OUTPUT INTO as a separate assignment with its own parameters. Reuse
  normal conversion and width checks. A failing later row must unwind both
  tables. Audit remaining raw physical writes, including table-valued function
  materialization. INSERT EXEC now uses typed assignment (see below).
- Share checked numeric TDS conversion across rows, fast cells, variants and
  output parameters. Send money widths explicitly. Rust callers of the
  fallible row and value encoders must handle errors. Verify variant
  precision, temporal metadata and return status conversion next.
- Bounded RPC INSERT used 11,000 Rust allocations (737,000 bytes) per 1,000
  warmed calls before deferred diagnostic formatting and borrowed arguments.
  The measured fitting workload now uses zero. This excludes SQLite.
- Local tests exercise exclusive writer contention, process termination and
  WAL reopening, and isolated per-instance sessions. Still open are read
  isolation during contention, lock admission races, cancellation, schema
  invalidation, and multi-file crash recovery. Verify ANSI code pages beyond
  CP1252 and best-fit mappings independently. All live profiles remain pending.

## Snapshot retention and connection reset

- Keep a version pin until commit, rollback or session drop. Registration
  and version publication share a mutex. Above 200,000 tracked keys, collect
  only versions invisible to every outstanding reader. Long snapshots can
  retain more memory. Compiled writes fall back while a pin is active.
  Registration racing an already admitted write remains unverified.
- Do not use partial rowid probe results for lock admission. An incomplete
  probe locks every row. Table-level versus row-level snapshot conflict
  tracking still needs independent validation.
- Autocommit trigger writes use a session transaction so nested BEGIN and
  COMMIT see the enclosing statement. Babelfish JDBC/BABEL-2079 covers this.
- Switching databases via USE during an open transaction is supported
  via multi-database transaction coordination (each participating database
  keeps its own live SQLite connection and savepoints until COMMIT, ROLLBACK,
  or session disconnect); switching inside a replication archive boundary
  remains unsupported and raises PocketTSQL error 50000. A failed reset must
  prevent dispatch of the associated request. The inline path closes the
  connection on failure. Buffered dispatch sends an error.
- Checked TDS encoders reject invalid GUID and temporal representations and
  overlong binary payloads. Live temporal comparisons, variant properties and RPC return status remain open.

## Temporal, scalar and catalog audit

| Behavior | Classification | Evidence and next check |
| --- | --- | --- |
| TIME, DATETIME2, DATETIMEOFFSET | Partially compatible | Local SqlClient checks every scale, four offsets, NULL and following column alignment. Verify rounding before storage and year overflow against live servers. |
| DATETIME, SMALLDATETIME | Partially compatible | Native wire types, pre-1900 dates, minute maximum, rollover and fractional tick tests. Check conversion from higher precision inputs at half ticks. |
| Decimal RPC | Partially compatible | 42 signed boundary values through SqlClient and malformed wire tests. Check errors and TVP precision against live servers. |
| Migration verification | Partially compatible | Live verification checks every projected row using typed comparisons. BACPAC compares decoded values and multiplicities. Validate framing against independently exported DacFx archives. |
| OBJECT_ID, PARSENAME | Partially compatible | Local schema, escaped delimiters, prepared temp lookups and type filters. Other database catalogs, global temporary tables, metadata visibility, non-dbo defaults and collation profiles need verification. |
| Temporary DDL rollback | Partially compatible | DROP, recreate, savepoint rollback, full rollback and commit checked on a single connection. Check ALTER, disconnect, nested procedure scope and reset failures. |

### Decisions

- TDS date/time layout depends on the declared type and scale. Keep UTC
  wire fields separate from local DATETIMEOFFSET fields. Ordinary RPC,
  fast RPC, client reads and variants share checked decoding. Reject invalid
  lengths, offsets and ticks before constructing a value. The legacy types
  reuse the engine's rounding rules and retain their native wire types.
- Decode unsigned decimal magnitude before applying the sign. An out-of-range
  magnitude must fail before conversion to a signed representation. Validate
  decimal metadata, sign and target precision in the shared scalar reader.
- Resolve OBJECT_ID at execution, including prepared statements. Preserve
  quoted name boundaries. A table name containing a dot used to be parsed
  as an attached database reference. Schema and table pairs could also share
  the same physical name. New ambiguous names use a distinct encoded
  namespace. Existing catalogs continue using their stored physical names.
- On rollback, identify temporary tables by physical storage identity.
  A name can be dropped and reused with a different schema in the same
  transaction. Retain dropped metadata until the outer transaction ends
  and reconcile it against SQLite's restored temporary tables.

## Migration integrity

Keep the source quiescent during live migration. Rechecking counts and page
widths catches incomplete reads but cannot establish a consistent snapshot
under concurrent writes. Keyed scans page in primary key order. Different
source and destination sort rules can cause a verification mismatch.
Without a primary key, one query reads the whole relation to avoid paging
across ties. Verification compares duplicate counts independently of order.
Allow memory for both results and the comparison map. The source response
must fit the TDS client message limit. Computed columns and rowversion are
excluded. Non-null geometry, geography and sql_variant imports fail explicitly
until reference IDs, extra ordinates and variant metadata can be preserved.

A failed target batch rolls back its own inserts. Earlier committed batches
remain. Treat a failed import as incomplete. The CLI exits unsuccessfully
on verification mismatch. Local loopback coverage includes 2,003 keyed
and 2,003 unkeyed rows in each of three encryption modes. A separate test
mutates the final row without changing cardinality. SQL Server 2022 and
2025 source runs, concurrent source changes and restart recovery remain open.

### Offline archive boundaries

BCP decoding rejects incomplete fields, invalid lengths, nulls in required
columns, malformed UTF-16, invalid temporal ranges and inconsistent decimal
headers. The public Rust helpers `decode_utf16le_bytes` and
`format_sql_literal` now return `Result`. Update callers to propagate errors.
The local archive fixtures use a 19-byte decimal payload and five bytes of
100 ns ticks for TIME(3). The decoder retains the existing local wall clock
interpretation for BCP datetimeoffset. TDS supplies UTC. Verify these
assumptions with real exports at all scales and across offset day boundaries.

BCP verification keeps decoded rows for one table, queries the target and
compares typed multisets across all archive members. Plan memory for both
row sets and the count map. This catches changes after decoding but cannot
detect a consistently misdecoded archive, missing input files, or an error
in the source model. A successful local comparison does not certify DacFx
or SQL Server interoperability.

Archive preflight rejects unmatched BCP members and ambiguous table mappings.
Dry runs and replacements decode every mapped member and check literal
conversion before opening the destination. Replacement therefore reads the
members twice. This assumes an unchanged archive. It does not provide an
atomic database swap. DDL, constraints or I/O failures during loading can
still leave an incomplete replacement. Keep a backup until verification.

### Index and constraint identity

Use the persisted constraint flag in sys.indexes, sys.key_constraints,
sys.objects, INFORMATION_SCHEMA and sp_helpconstraint. A filtered unique
index is an index, so its predicate must survive migration. Inline primary
and unique names are retained by the parser and binder for new tables.
Previously discarded names cannot be recovered from the catalog alone.

The local differential fixture checks five views. The live loopback test
imports a filtered unique index, accepts an out-of-filter duplicate and
rejects an in-filter duplicate. Query errors for index predicates, checks,
table types, sequences and synonyms abort extraction. Failure to create a
unique index or foreign key aborts loading even without strict module mode.
Still verify metadata visibility with restricted source credentials and
disabled or untrusted constraints against SQL Server.

### DDL integrity and enforcement

Physical table and index changes share a statement savepoint with their catalog
mutations. Rebuilding a table reads the hidden flag from table_xinfo, copies
primary keys, uses a fresh staging name and restores explicit indexes and
triggers. A failed multi-column DROP must retain earlier columns and the
caller's transaction. A referenced table cannot be dropped even when the
referencing table is empty or its foreign key specifies ON DELETE CASCADE.

Foreign key components use persisted column IDs and primary key order.
CREATE and ALTER share the reference clause generator. ALTER adds a physical
constraint so later writes, including parent deletes, enforce it. Newly
created temp tables and table variables also install nullable unique key
guards. ALTER INDEX rebuilds those guards in the same savepoint as the
ordinary index. Local tests cover duplicate NULLs, failed rebuild, composite
primary keys, non-contiguous column IDs, a comma in a key name, check
enforcement after WITH NOCHECK ADD, and cascading deletes.

Known gaps and next checks

- Table rebuild takes table-sized work. Referenced or attached tables currently
  reject rebuild. Check identity high-water persistence, rowid-dependent
  structures, generated columns, schema changes during concurrent reads and
  changes to tables with existing untrusted constraints.
- Adding a primary key via ALTER, dropping primary or default constraints and
  adding an inline key with a new column currently return an explicit error.
  Recheck legacy unnamed inline constraint removal and disabled unique indexes.
- Disabling enforcement uses connection-level settings. Reject multi-step
  writes and trigger execution when suspension is needed. Reject foreign key
  suspension in an active transaction and ambiguous parent mutations. Audit
  fast paths, selective constraint toggles, untrusted rows and error states.
- Existing databases may contain wrong foreign key column IDs from older
  ALTER operations. Audit before migration. Check unique target eligibility,
  composite ordering and key_index_id against live SQL Server. Multi-table
  DROP still needs statement-wide rollback across individual drops.

### Journal transition

A transient lock in the encrypted backup test reproduced in one of three
isolated runs. Before changing file storage, checkpoint and require SQLite
to confirm DELETE mode. Retry busy or locked transitions within one deadline
and leave journal removal to SQLite. The backup and restore test passed five
consecutive isolated runs afterwards. A separate test holds a reader across
a write, verifies timeout, releases the reader, reopens the database and
checks both committed rows. The particular racing connection was not
identified. Concurrent opens during conversion, crash-safe file replacement
and recovery across filegroups still require verification.

At ef81ec8, locked workspace tests ran serially with 239 passed, zero failed,
zero ignored. Workspace Clippy passed with all targets and warnings denied.
The SQL Server comparison harness ran locally without reference credentials.

### Foreign key binding and migration dependencies

Persist the eligible referenced index ID at constraint creation. Match key
ordinals without INCLUDE columns. Use this binding for catalog reads, driver
metadata and destructive DDL checks. A legacy binding without a unique
answer stays unresolved and conservatively blocks unique index removal.
Legacy incorrect column IDs still need reconciliation. Compare selection
among duplicate eligible keys, reversed columns, disabled indexes, driver
nullability and non-primary key names with live SQL Server. Rejecting
DISABLE on referenced keys is a limitation.

Preflight live source models and distinct destination paths before opening
targets. Install parent constraints before dependent constraints because
rebuilding an already referenced table could affect its children. Cycles
including self references remain unsupported by this migration strategy.
Live disabled or untrusted definitions are rejected where checked. Audit
BACPAC flags separately. Sources must remain stable between inspection and
copy. Destination replacement is not atomic across databases.

Local checks include a three-table reverse dependency chain after reopen,
failed writes with error 547, duplicate targets and disabled source checks.
The SqlClient capture includes key_metadata.sql for composite keys, cascade
and nullable survivors. All 16 local TypedOracleTests passed at 71fc031.
Live SQL Server 2022 and 2025 comparisons remain pending.

### Constraint identity across DDL paths

Permanent CREATE emits named table clauses for column CHECK and foreign
keys using the same names as catalog registration. ALTER ADD COLUMN refreshes
the binding scope and installs those rules through ADD CONSTRAINT under the
same schema savepoint. DROP requires an identifiable physical clause or
backing unique index. Matching only local column names could remove another
relationship on the same columns. Legacy unnamed or embedded physical clauses
now fail explicitly when they cannot be safely isolated. A migration for
those tables and live error and metadata comparisons are still pending.
Local tests cover selective drops, constraint enforcement after rebuild and
retrying a failed constrained column addition with the same names.

### Identity arithmetic

Custom IDENTITY generation for VALUES, DEFAULT VALUES, SELECT and INSERT
EXEC uses a statement-local range. Only requested offsets are evaluated.
Widen before multiplication and addition, then check the declared target
and the engine's i64 storage limit. The SELECT projection calls the same
checked implementation instead of SQLite arithmetic. Tests exercise BIGINT
exhaustion, empty input, descending SMALLINT, DECIMAL(3,0) and TINYINT.
Live comparison of error state, consumed gaps and side effects is pending.

### Persistent identity counters

For custom identities in main storage, an object-scoped catalog record holds
the last value independently of surviving rows. A statement savepoint and
writer acquisition serialize generation. Physical insert triggers advance
the record in increment order. Rollback reconciliation retains allocated
values for existing objects. TRUNCATE clears state atomically with rows.
Metadata and IDENT_CURRENT use the record. A migration restores a supplied
source counter even when it differs from current rows. Otherwise the loader
uses the extreme in increment order. Invalid counter conversions and failed
reseeds propagate as errors.

At 2b6cdff the local boundary tests covered deletion, rollback, constraint
rebuild, restart, reseed, truncate and name reuse. Two writers generated 80
distinct descending values without a unique key in each of ten additional
runs. At 4c14fc6 a local TDS migration resumed at -8 after deleting -5 from
a sequence starting at 4 with increment -3. All 16 migration tests passed.
These are local observations. Live SQL Server comparison is pending.

Older databases cannot recover deleted gaps without surviving counter
evidence. Custom identities on attached storage and decimal counters outside
i64 remain unsupported. Verify original database upgrades, explicit writes,
failed inserts, rollback races, crashes, native rowid range and reseed
semantics on empty tables, TOP, temporary objects and bulk paths. Recheck
the cost of writer acquisition and catalog triggers under contention.

### Identity values of failed inserts

Measured on SQL Server 2022 and 2025. A row that fails has used its identity value, like the rows
before it in the same statement: NULL (515), CHECK and foreign key (547), a repeated key (2601,
2627), truncation (2628) and conversion errors. Earlier versions kept the value only for a repeated
key. The compiled write path gives a failed insert to the general path, which keeps the counter.

Differences that remain:

- An insert of several rows uses the values of all rows up to the one that fails. Beyond 4,096 rows,
  with `TOP`, a trigger or a sequence, it uses one value if a value of the row is at fault.
- A failed insert in `MERGE` uses no value.
- An explicit value of a failed insert with `IDENTITY_INSERT` does not move the counter.

### Sequence objects

Measured on SQL Server 2022 and 2025.

- All `NEXT VALUE FOR` references to a sequence in one row have the same value, also those of default
  constraints and of every row that `UPDATE` changes. Earlier versions gave each reference its own.
- `OVER (ORDER BY ...)` gives the values in that order. Earlier versions ignored it.
- A sequence has the type of its definition and starts at the minimum (or, descending, at the
  maximum) of that type. Earlier versions returned bigint and started at 1 or -1.
- The counter survives a restart. Earlier versions kept it only in memory, so a persistent database
  repeated values, `ALTER SEQUENCE` without `RESTART` went back to the start, and a sequence in
  `master` could not be used after a restart. The catalog now covers the values ahead, as many as
  the cache size (50 without one). A clean stop saves the exact value. Any other stop can skip
  values. A transaction that takes more than half of the cache saves after its commit.
- `ALTER SEQUENCE ... RESTART` goes back to the start value, and a rollback restores the definition.
- `MERGE` fills an omitted column from a sequence default. Earlier versions left it NULL.
- The places that cannot use the function (11716 to 11742) stop the batch before its first statement.

Differences that remain:

- 11727 and 11731 come when the statement runs, after the results of the statements before it.
- An insert that fails while it converts a written value has not used the sequence of a default.

Resolved against SQL Server 2022 (`sequences_metadata_ddl.jsonl`): `sys.sequences` and
`INFORMATION_SCHEMA.SEQUENCES` return `sql_variant` with the sequence type (including alias types
in `user_type_id` and `DECLARED_DATA_TYPE`), `INFORMATION_SCHEMA.SEQUENCES` enforces metadata
visibility, cache size larger than available values emits informational message 11729,
`CREATE TABLE #t (... DEFAULT (NEXT VALUE FOR dbo.s))` reports 208, `EXEC` rejects
`NEXT VALUE FOR` with 102, `ROLLBACK` to a savepoint restores sequence definitions while keeping
allocated values, and `DROP TYPE` rejects types referenced by tables, modules, or sequences (3732).

### Text functions on char and nchar

Measured on SQL Server 2022 and 2025. `RTRIM`, `LTRIM`, `TRIM`, `UPPER`, `LOWER` and `REVERSE` return
varchar or nvarchar with the length of their input. Earlier versions kept char, so `SELECT ... INTO`
stored the trailing spaces again, and gave `REVERSE` nvarchar(max). A set operation and `COALESCE`
pad a value to the longer fixed-length char/nchar.

`HOST_NAME()`, `APP_NAME()` and `PROGRAM_NAME()` show the names that the client has sent. Earlier
versions returned a constant.

### Reserved words as names

Measured on SQL Server 2022 and 2025 with 185 words in 25 positions. A reserved word is a name only in
brackets or quotes, also after a dot: `t.Order`, `dbo.User` and `CREATE TABLE Plan (...)` give error 156.
Earlier versions accepted them, so a query could pass here and fail on the server. `t.IDENTITYCOL` and
`t.ROWGUIDCOL` are columns. `CURRENT_DATE` is a value at compatibility level 170 and gives 156 below it.

Differences that remain: the server reports more errors after the first one, `HOLDLOCK` and `INDEX`
give 1018 there, and a function word without its argument list (`WHERE LEFT = 1`) gives 102 there.

`STRING_AGG(COALESCE(CAST(c AS nvarchar(max)), N''), ...) WITHIN GROUP (ORDER BY id DESC)` beside a
`CAST(COUNT(...) AS bigint)` ignores the ORDER BY on SQL Server 2022 CU28, not on 2025. PocketTSQL
keeps the order at every level.

### TOP and identity scope

The complete serial workspace at 6d029c3 passed 249 tests. Subsequent
changes move generated identity projection outside the limited INSERT
source, preserve omitted defaults and mark SCOPE_IDENTITY as volatile.
Batches get fresh identity scope while @@IDENTITY remains session state.
A shared TOP check prevents negative limits from reaching SQLite as
unbounded UPDATE or DELETE. Percentage cardinality uses ceiling without
a fixed rounding offset. Local checks include tiny percentages, failed
writes with unchanged rows, zero rows at exhausted capacity and a separate
SqlClient batch after a rollback gap. At cea217f, 36 boundary tests and
16 typed SqlClient tests passed locally, as did workspace strict Clippy.

Live checks for identity_limits.sql, exact errors and row counts remain
pending. Audit TOP with repeated volatile sources, empty sets, ordinary
DEFAULT VALUES, MERGE, WITH TIES, SET ROWCOUNT and joined DML. Check plan
reuse, trigger nesting and scope restoration on failures. Benchmark the
custom identity projection under large VALUES batches.

### Statement row limits and pagination

Apply SET ROWCOUNT to the final SELECT or write, outside intermediate
relations. For INSERT combine it with TOP before identity generation.
Materialize a percentage source once to keep the denominator and selected
rows consistent. Compiled writes must fall back when session planner options
change. SQLite uses negative LIMIT for unlimited reads, so validate FETCH
and OFFSET parameters before passing them to storage. The physical planner
defers invalid or unresolved values to checked execution.

The prior full run had 250 passes and one failure. The trigger test expected
the earlier batch's SCOPE_IDENTITY in a new batch. Preserve both original
trigger assertions inside the inserting batch and additionally verify NULL
and the connection identity in the next batch. See Microsoft Learn
[SCOPE_IDENTITY](https://learn.microsoft.com/en-us/sql/t-sql/functions/scope-identity-transact-sql?view=sql-server-ver17),
[SET ROWCOUNT](https://learn.microsoft.com/en-us/sql/t-sql/statements/set-rowcount-transact-sql?view=sql-server-ver17)
and [pagination errors](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-10000-to-10999?view=sql-server-ver17).

Local checks passed for 65 Rust tests and strict workspace Clippy. The
rowcount.sql capture passed locally within 16 SqlClient tests before the
pagination change. Verify live row limits, error state, empty inputs,
assignment queries, trigger/RPC context, NULL offsets and execution costs
of materializing large percentage inputs. Limited DEFAULT VALUES currently
requires a free SQLite rowid alias on ordinary tables.

### Physical write targets and MERGE

Binding rejects TOP and OFFSET in one query scope (10741) while parsing
retains the tree. The original core test now asserts this error, then
checks its original result values using nested scopes. The sqlcmd script
uses the same nested form. The unchanged parser test and both revised
execution tests passed locally.

Use a physical row identifier not hidden by a declared column. Distinct
eligible keys form the input to limited writes, including joined targets
and derived writes. TOP PERCENT counts a materialized set of those keys.
Fail when all SQLite aliases are hidden and physical addressing is required.
Check legacy triggers and search indexes created before alias selection,
column renames, internal projection name collisions, planner fallback and
volatile joins against live instances. Verify joined multiplicities and
row security independently. Benchmark lock probes and large target sets.

MERGE now resolves matches and selects actions before applying mutations.
Repeated actions on an existing target produce 8672, except that DELETE can match a row twice. Source reads and
changes share a statement savepoint. Assignments use the same checked
conversion as ordinary writes and inserts consult the custom counter.
The pending actions retain old values in memory. Evaluate spill behavior,
concurrent schedules, trigger firing, permissions, row security, computed
defaults, output metadata, action expression subqueries and error details.
The 44 local boundary tests, strict Clippy and 16 local SqlClient tests
passed including merge_snapshot.sql. Live 2022 and 2025 runs still pending.

### MERGE access and trigger boundaries

Check source reads and declared target actions before mutation, including
actions that ultimately affect zero rows. Apply target filter predicates
to both match scans. Group transition rows by action and expose the whole
statement count to each AFTER trigger. The statement guard covers trigger
writes. Direct OUTPUT with enabled action triggers fails with 334.
MERGE with applicable INSTEAD OF triggers is explicitly unsupported.
Local checks cover permission denial, tenant filtering, empty actions,
mixed insert/update/delete and rollback on THROW. The SqlClient workload
merge_events.sql records ordered audit rows and final stock independently
of trigger firing order. SQL Server 2022/2025 comparisons remain pending,
including permission combinations, policy block predicates, nested
triggers and error state. Verify subqueries in action expressions against
a stable pre-write snapshot before claiming general MERGE compatibility.

### MERGE assignment visibility

A local target SUM of 30 plus each source key produced 31, 53, 87 as
successive actions observed earlier writes. Evaluate typed assignments
after matching and before mutating the target, including INSERT expressions.
Two reversed source orders now yield 31, 32, 33. The typed SqlClient
workload covers insert-first ordering. Verify live acceptance and output
on 2022/2025. Prepared values increase peak memory with affected rows
and assignment width. Measure spill needs and identity/error ordering.

### Repeated assignment targets

Validate explicit column lists before handing assignments to SQLite.
The same rule applies to each MERGE clause independently, including
unselected actions, to OUTPUT INTO, and to trigger and INSERT EXEC
paths that bypass normal write binding. Error 264 follows Microsoft's
[engine error catalog](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-0-to-999?view=sql-server-ver17).
Local tests cover short and wide lists, case variants and empty matches.
The check uses the binder's ASCII case-insensitive identifiers. View
aliases resolving to one column, case-sensitive catalogs and live
error precedence remain unverified.

### Transition expressions and materialized assignments

UPDATE returned two NULL cells for subtraction and CASE. MERGE used a
different partial interpreter and inferred source wildcards from target
columns. Both now lower expressions once over parameterized row images.
MERGE binds its action as NVARCHAR(10) and checks OUTPUT INTO conversions.
Local tests verify values, source wildcard width, overflow rollback and
empty-match rejection of aggregates. Capture single-row outputs in
transition_output.sql so the oracle does not depend on DML row order.

[SQL Server OUTPUT restrictions](https://learn.microsoft.com/en-us/sql/t-sql/queries/output-clause-transact-sql?view=sql-server-ver17)
exclude aggregate functions and INSERT EXEC. The v0.67 scenario now
checks error 483 and unchanged tables before running a valid INSERT EXEC.
See [engine errors 158 and 483](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-0-to-999?view=sql-server-ver17).
Subquery and window diagnostics, UDF restrictions, nullability, trigger
restrictions, output destination permissions and large projection costs
still require reference testing.

INSERT EXEC used to truncate or pad procedure results when generating
identities. Check every result shape, including empty results, before
writing. Use RETURNING for actual trigger rows in place of a rowid range.
Physical and INSTEAD OF inserts share VALUES and SELECT lowering. Stored
procedure results and OUTPUT INTO use checked assignments for each
source schema. Local tests cover rollback of a prior result and a
procedure side effect, overflow, width checks and reordered columns.
TypedOracleTests records procedure errors and checks persisted values.
Pending live verification includes identity gaps after failure, TOP
evaluation order, nested procedures, default columns and view triggers.

### OUTPUT access and trigger dispatch

A writer could copy row images to a table without INSERT permission or
read data through OUTPUT without SELECT. Check the resolved destination
and authorize the modified object's columns when referenced. Literal-only
output needs no image access. The current permission model checks whole
objects. SQL Server column grants and cross-catalog behavior remain open.
Reject cross-catalog destinations that cannot be validated locally.

[OUTPUT rules](https://learn.microsoft.com/en-us/sql/t-sql/queries/output-clause-transact-sql?view=sql-server-ver17)
and [errors 330–334](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-0-to-999?view=sql-server-ver17)
drive destination eligibility and direct output checks. Use one set of
images for OUTPUT INTO and triggers. A single scan supplies both images
of INSTEAD OF UPDATE. Local cases cover both trigger timings and all
three verbs. SqlClient records denied operations and the final contents
of the modified, capture and trigger log tables. Live comparison pending.
Audit temp constraints, CTE/view writes, alias resolution and contention.

### Identities across OUTPUT INTO

A custom IDENTITY(10,3) capture column stored NULL for every output row.
Bind counter metadata with materialized inserts, then acquire the range
inside the statement write guard, after source evaluation. Generate one
checked identity per captured row. INSERT EXEC shares that assignment
layout. Refuse explicit capture identities with IDENTITY_INSERT off.

A separate SQLCMD case returned physical rowid 1 for an explicit source
identity of 88 when a destination insert replaced the connection rowid.
Capture the source identity as a private RETURNING field and keep it
out of public rows and metadata. Local scope and connection results
are both 88. TypedOracleTests records both values for comparison with
live SQL Server. Identity order between rows in one capture is not
assumed. Pending checks include failed-statement gaps, nested triggers,
temporary destinations, rollback schedules and concurrent writers.

### Private RETURNING transaction boundary

The first full suite after adding explicit identity capture exposed an
autocommit regression. The migration test found 250 persisted rows after
failure of a second insert. A private RETURNING still needs the same
statement savepoint and outer transaction enrollment as public OUTPUT.
Enter the shared write scope before executing it. The unchanged migration
test and a new named-savepoint rollback case now pass locally.

A debug SQLCMD probe of UPDATE OUTPUT INTO with custom destination IDs
verified counts and sums for 10k and 50k rows. With a concurrent test
suite, medians of three end-to-end samples were 211 ms and 1276 ms.
Sampled peak server RSS was 68368 and 86288 KiB. A single matching row
on 50k took 145 ms versus 102 ms for plain UPDATE. These include client
startup and sampling delays and are not release benchmarks. Profile
the full UPDATE preimage scan and per-row projection on isolated hardware.

### Transition images and generated tokens

Capture UPDATE preimages with a statement-scoped storage trigger and
read completed images by physical key inside the write scope. Prepare
the projection once per batch. SQLite RETURNING runs before AFTER
triggers, so stamped INSERTs also need a keyed lookup before publishing
OUTPUT, inserted or procedure results. Snapshot tables retain their
source tokens. Declared temporary tables use a separate local counter.
Backfill newly added columns in the DDL savepoint. Reopening a database
upgrades the trigger definitions without invalidating client tokens.

Warm Go TDS debug benchmark on Apple M3 Pro, three iterations per case.
At 10k and 50k rows a single captured UPDATE went from 10.58 and
48.54 ms to 0.74 and 0.97 ms respectively. Whole-table capture went
from 102.87 and 567.08 ms to 105.84 and 557.35 ms. Baseline activity
included concurrent tests. These measurements suggest a substantial
point-update improvement and no clear bulk change. Repeat on release
builds under controlled load.

Open checks include counter reuse after rollback, tempdb-wide allocation
across sessions, old databases containing duplicate zero tokens, very
wide transition projections, and stamped SELECT INTO. The SqlClient
oracle compares eight-byte tokens within each database, including
unchanged rows and no-op updates. Live 2022 and 2025 runs remain pending.

Local SQLCMD reproduced @@DBTS 2 → 1 → 2 after an UPDATE, full rollback
and another UPDATE on the same row. A client that retains an aborted
token may later match another write. TypedOracleTests now compares
token reuse as an event for both transaction and savepoint rollback.
Do not infer server parity from a successful local state restoration.
The counter currently participates in SQLite rollback. Any replacement
must coordinate concurrent sessions and durable restart, including
transactional DDL. A process-local increment alone cannot establish that.

After extending the main database allocation snapshot, the same local
SQLCMD schedule yields 2 → 2 → 3. Full and named rollback restore the
row but retain the allocation watermark. This protection covers normal
rollback completion. After a full SQLite rollback, the conditional
watermark update is a separate write. Another connection or a crash
can intervene. Verify that gap separately from statement failures,
temporary tables and attached databases.

### Rollback writer ownership

The post-rollback race above reproduced twice in ten 50-round memory
runs with separate Go TDS connections. A competing writer received the
same eight bytes as an aborted UPDATE. The engine now starts an internal
root savepoint before materialized transaction work, rolls back to it
and commits only restored counter positions under the original writer
lock. User savepoints occupy a separate namespace. Plain read rollback
still ends the transaction directly. Autocommit multi-step statements
acquire the writer before reading transition rows to prevent a late
lock upgrade after effects have begun.

After both changes, 20 × 50 memory rounds passed, followed by 5 × 50
rounds each on memory and directory storage. The Go scheduler can vary
the interleaving. This does not cover abrupt termination before the
counter commit, temporary counters or attached database writers.
Warm debug Go UPDATE OUTPUT benchmark during Rust tests measured
0.92/0.76 ms for a single row on 10k/50k and 130/511 ms for all rows.
Mixed bulk results merit isolated measurements before release.

### Recovery of in-flight allocations after process death

Five post-acknowledgment restart runs restored the original row and
did not reuse the aborted token. Killing the server while the client
still held the transaction open reproduced reuse in 3/3 exploratory
runs and in the standalone probe. Original, exposed, restored and next
were 1, 2, 1, 2. The row is restored correctly. The uncommitted watermark
is lost with the write. This is a local concurrency risk. Live SQL Server
comparison is still required.

Directory-backed databases now have a persistent random allocation
domain in the catalog. The storage trigger passes it and the current
counter to a non-deterministic SQLite function registered on session
and writer connections. A separate SQLite file in the same directory
records the inclusive high watermark per domain. Each range of up to
4,096 values commits under BEGIN IMMEDIATE and synchronous FULL before
its first use. Issuing a token advances the shared in-process position
even if the calling statement aborts. A stale range is skipped if the
stored counter overtakes it. The signed storage ceiling is checked.
Unused ranges can leave gaps on restart or connection churn.

From tests/go-compat with the debug server built, run
`go test -run Watermark -count=3 .`. The default suite now includes
both SIGKILL schedules, a single UPDATE and an UPDATE followed by
5,000 INSERTs inside the interrupted transaction. It verifies the
pre-crash count, restored row, and a next token above the observed one.
All three runs passed locally, including a blocked reservation store
that must reject the write atomically. The Rust allocation test covers
disjoint range holders and exhaustion. Neither test simulates power
loss or establishes SQL Server parity.

The file contains random domain IDs and integer limits, outside the
database's TDE file. Keep it with the data directory. The domain moves
with the database on rename. Database-only backups retain committed
values but do not include reservations. Cross-directory restore, loss
of the allocation file, concurrent independent server processes,
temporary counters and exact @@DBTS visibility need separate validation.

The directory Go suite additionally checks a backup followed by writes,
sp_renamedb and WITH REPLACE in the original directory. The restored row
retains its backed-up token and the next write exceeds all previously
issued tokens. Two live server processes also alternated twelve committed
updates against one database, each observing the prior writer's value.
Both schedules passed three runs. Alternation exercises stale leases,
not simultaneous cross-process rollback or crash.

Local debug Go BenchmarkStampUpdates on Apple M3 Pro, three runs of
five directory-backed 5,000-row updates with Rust tests active, gave
medians of 8.72 ms plain and 24.11 ms stamped. This compares the full
trigger and allocation path against an unstamped table. It does not
isolate the incremental cost of reserving ranges.

Go TestStampSchedules uses seeds 1907, 4513 and 8821 with 120 steps
each. The model restores visible values and tokens on rollback without
rewinding the highest observed allocation. Each step checks every row
and its eight-byte stamp in key order. Seed 4513 disables idle connections
to exercise disconnects. The others allow pool reuse. Three repeated
runs passed. This is local state-machine evidence, not a live oracle.

### Compound queries and copied tables

The AST locates an INTO target through the first operand. Dispatch uses
that target for DDL permission, schema invalidation and transaction
materialization, even with UNION. Projection rows are inserted before
installing generated-column triggers inside the DDL savepoint. Raise
the destination counter past copied tokens when needed across database
domains. Persistent, local and global copies retain the source bytes
until the next write. Test the first UPDATE even if no value changes.

[Microsoft rowversion documentation](https://learn.microsoft.com/en-us/sql/t-sql/data-types/rowversion-transact-sql?view=sql-server-ver17)
describes duplicated tokens with SELECT INTO. Exact counter movement
in tempdb, identity inheritance, failure leaving an empty table, and
cross-database projection metadata need live checks. Cross-database
destinations inside a transaction currently fail explicitly. The local DDL savepoint can remove the entire destination
on load failure.

[SQL Server set precedence](https://learn.microsoft.com/en-us/sql/t-sql/language-elements/set-operators-except-and-intersect-transact-sql?view=sql-server-ver17)
requires INTERSECT before UNION and EXCEPT. Preserve right-hand compounds
as derived tables during SQLite lowering. Only UNION combines operand
nullability. Reject ALL on INTERSECT and EXCEPT instead of discarding it.
Three seeded campaigns exercised 384 mixed integer/NULL queries against
a local multiplicity model. Failed cases reduce by deleting terms.
The shift review workload checks 288 occupancy variants, plus exact
ordered rows and metadata through the SqlClient oracle. Local success
does not establish SQL Server parity for mixed collations or numeric
types, or guarantee parity of recursive CTEs.

### Identity inheritance and catalog ownership

Direct projections from one bound base table carry identity ordinal,
seed and increment into CREATE. Wildcards and aliases use source
positions. Reject inheritance for joins, set operations, computed
projections, duplicate direct projections and remote sources. The
[SQL Server SELECT INTO rules](https://learn.microsoft.com/en-us/sql/t-sql/queries/select-into-clause-transact-sql?view=sql-server-ver17)
motivate this split. Destination values initialize an independent counter
after the row copy, without transferring the primary key. The SqlClient
oracle records the first generated value for filtered, empty, renamed
and local temporary copies. Live confirmation remains pending.

An INSERT target must retain its catalog. A bare object ID can select a
completely unrelated identity counter in main. Global temp inserts into
a copy of IDENTITY(10,3) produced 16 twice when the source and tempdb
object IDs matched. The binder now retains the resolved storage alias,
and a missing external target cannot fall through to a same-named local
table. A local temporary table uses session-private state. Test explicit
INSERT, identity override, truncation, reseeding, independent sessions
and rollback separately. Derived-table, CTE and view identity lineage,
temporary IDENT_CURRENT, explicit IDENTITY() projections and exact
metadata parity remain open.

Rollback also has to record the owning catalog. The two-client directory
fixture previously reused global ID 31 after rollback instead of advancing
to 38. Snapshot each writable attached catalog before rollback and restore
only its surviving counters. Preserve local temp stamps and identity
positions when their tables survive. The directory fixture passed three
repeats after the change. The embedded test combines three independent
generators and verifies both full and named rollback.

### Adding an identity to populated storage

Reject multiple, nullable and nonintegral identities when binding DDL.
Implicit non-nullability applies even without a primary key. Before this
change, ALTER ADD did not persist the generator and duplicate projections
could accept NULL after losing identity. Backfill via a materialized list
of physical keys and checked ordinal arithmetic. Validate both ends of
the range before assigning rows. Publish catalog state, storage and the
next counter together. Dropping a non-key identity removes its trigger
and counter inside the same DDL savepoint. The physical default used
during SQLite ADD is a placeholder. Verify bulk loaders that bypass
ordinary INSERT binding, old catalogs, temporal tables and filegroups.

Local Go BenchmarkIdentityBackfill on an M3 Pro, directory storage,
debug build with concurrent Rust tests, averaged 29.4 ms for 10,000
rows and 133.5 ms for 50,000 rows across three timed ALTERs per size.
The benchmark checks distinct count and endpoints after each ALTER.

### Projection provenance and TDS row layout

Derive identity flags from resolved references before aliases and computed
expressions obscure their origin. Preserve null extension in the binder
and the native planner before reducing joins. The optimizer still needs
the original table constraints for its base scans. A native CASE can
return a branch directly only if the inferred representations agree.
Route heterogeneous or explicitly NULL arms through the binder. Include
an omitted ELSE and nullable later arms when deriving nullability.

A TDS result column's declared nullability determines both the flag and
the choice of fixed or length-prefixed encoding for legacy scalar types.
Both result sinks use the same decision. A NULL for a fixed-width field
is a contract violation. Parameter and variant framing remain separate.
Local SqlClient checks cover matched and unmatched outer joins across
11 fixed-width types and ALTER ADD IDENTITY. The migration tests exercise
nullable catalog fields. Verify live server metadata for these scenarios,
including views, nested joins, CASE, and computed expressions. Audit
other planner paths for identity propagation and null-producing expressions.

Go BenchmarkIntegerLayout reads 10,000 INT and BIGINT pairs on a warmed
connection, checking every key and an integer outside exact binary64 range.
Three local debug runs of ten reads on M3 Pro during the workspace suite
gave medians of 10.50 ms for NOT NULL and 10.52 ms for nullable columns.
These timings include client decoding and do not establish a speedup.
The bounded RPC streaming tests still measured zero Rust allocations for
1,000 warmed calls including the test with a preallocated TDS output buffer.

### Projection scope before optimization

A projected relation exposes only its output names. Native planning used
to accept `SELECT d.hidden FROM (SELECT k FROM T) d` and return base-table
values. Resolve inner filters against the input scope and outer references
against the complete output map. Reject unresolved projection inputs before
flattening. Use the normal binder for nested projection boundaries, mixed
stars, projected stars requiring original output order, computed tables
and derived sublinks whose separate scopes the native scan cannot preserve.
Carry identity from the resolved column into explicit projections just as
for stars. Null extension belongs to the exposed result, not the base table.

Validate duplicate exposed names per FROM list before planning. See
[SQL Server errors 1011–1013](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-1000-to-1999?view=sql-server-ver17).
Do not substitute unqualified WHERE references through a join before
binding. A projection of one side's star over a join also cannot be
substituted as an unqualified column. Restrict substitution to direct
references and single-source stars. Confirm exact error state, names
across schemas, case-sensitive identifier rules and deferred module
binding on live servers. See the ordinal binding checks below for duplicate output names.
Recursive view expansion and multi-level correlated references need
separate coverage.

SqlClient ProjectionCampaign uses seeds 7817, 11213 and 31627. Each seed
builds 32 projection chains with aliases, filters, shadowing and hidden
references. A one-to-one join must preserve the observed result, including
metadata or failure. On failure, remove layers while retaining a failing
case and report the seed, setup and reduced SQL. These are local invariants
until a version-checked SQL Server connection is supplied.

Go BenchmarkDerivedProjection checks 500 ordered keys and column names
from 1,000 source rows. On an M3 Pro debug build the named projection
took a median 2.11 ms before the rewrite and planning changes and 0.88 ms
afterwards. Direct projection took 0.83 ms in both runs. Three groups of
ten warmed reads include network and decoding. Background load varied.
Single-source projections without aggregates no longer invoke native join
planning solely because they have a derived wrapper. Recheck release
throughput, joined derived scans and prepared plans separately.

### Ordered column lists and view validation

A duplicate inner label used to redirect both output fields to the first
SQLite column. For example a pair (1, 10) became (1, 1). Apply explicit
names by ordinal before looking up any output by name. The binder uses
a positional CTE for derived tables, views and APPLY. A declared CTE
already has a positional list. Check the exposed namespace for duplicates,
missing labels and width mismatches. Validate a view definition before
changing the catalog. The driver checks that a rejected replacement
leaves all nine prior rows available through the old names.

The diagnostics follow Microsoft's [table expression errors](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-8000-to-8999?view=sql-server-ver17)
and [view errors](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-4000-to-4999?view=sql-server-ver17).
Live state and precedence comparisons remain pending. Verify short view
lists, anonymous outputs under generated aliases, omitted VALUES column
lists, duplicate view definitions at dependency refresh, and the case
sensitivity of exposed names. See the APPLY transport decision below.
Validate CROSS APPLY separately from OUTER APPLY against a reference.

Local differential_oracle fixture runs at 8f864d9, default compatibility
per profile. These counts repeat shared scenarios. Each profile also
passed ten local compile and syntax error checks.

| Profile | Level | Passed | Skipped | Failed |
| --- | ---: | ---: | ---: | ---: |
| 2016 | 130 | 678 | 29 | 0 |
| 2017 | 140 | 678 | 29 | 0 |
| 2019 | 150 | 679 | 28 | 0 |
| 2022 | 160 | 701 | 6 | 0 |
| 2025 | 170 | 706 | 1 | 0 |
| Azure | 160 | 701 | 6 | 0 |

The latest Go projection benchmark medians in ms were 0.813 direct,
0.854 named, 0.823 wildcard and 0.835 nested. Same local methodology
as above. The generated SqlClient checks compare each of 96 projection
chains both with and without a one-to-one join. No live server was used.

### APPLY row transport and document fidelity

Previously user text resembling a binary marker was decoded into bytes.
The internal transport for derived APPLY, VALUES and multi-statement
table functions now distinguishes text, NUL-containing UTF-8, blobs,
binary64 bits, integers and NULL. Only the outer join introduces missing
rows. Output formatting for XML and JSON no longer interprets the storage
marker. Review persisted CDC keys separately before changing their format.
Check large-value memory cost and inline TVF metadata against live servers.

FOR JSON uses one row writer for scalar and statement projections. Write
exact decimal tokens directly, preserve projection order, and use Base64
for binary. Use the documented [SQL type mappings](https://learn.microsoft.com/en-us/sql/relational-databases/json/how-for-json-converts-sql-server-data-types-to-json-data-types-sql-server?view=sql-server-ver17)
and [escaping rules](https://learn.microsoft.com/en-us/sql/relational-databases/json/how-for-json-escapes-special-characters-and-control-characters-sql-server?view=sql-server-ver17)
as hypotheses for the live comparison. Check Base64 slash escaping, AUTO
grouping, temporal formats, MONEY, raw fragment detection and empty sets.

The section "JSON" at the end of this document has the rules of the JSON
functions, of `OPENJSON` and of broken texts and paths.

Local SqlClient seeds 2999, 5077 and 8731 cover 72 RPC datasets across
three APPLY shapes. Seeds 2063, 6841 and 11719 cover 72 nested documents
through three query shapes with ordered duplicate keys and exact
DECIMAL(38,9) results. Reductions remove columns or nesting layers.
The Tedious check combines JSON mutation, OUTER APPLY and OPENJSON.
Live comparisons still require version-checked SQL Server endpoints.

### FOR JSON schema checks and RPC validation

Bind output names and paths before reading rows, including empty inputs and
nested projections. The [Microsoft error catalog](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-13000-to-13999?view=sql-server-ver17)
assigns 13605 to unnamed PATH expressions. The earlier fixture expected
13600, which now has separate coverage for AUTO without a table. Live
checks of error state, severity and precedence remain pending.

At f0ae159 all 49 local SqlClient tests passed with both 6.1.1 and 6.1.8,
along with six Tedious tests and the Go suite. Go debug document transport
medians for 1,000 rows (three runs of ten reads during workspace testing)
were 7.01 ms direct, 8.65 ms nested, 14.38 ms APPLY and 15.85 ms nested
APPLY. These are local timings without a controlled release baseline.

The three bounded RPC checks passed again. The warmed SELECT, INSERT and
preallocated TDS writer each measured zero Rust heap allocations across
1,000 calls. Preserve the shared assignment prefix helpers when optimizing
binding. A scalar count would admit 51 emoji into NVARCHAR(100) even though
they occupy 102 UTF-16 units. These checks do not measure SQLite internals
or the complete network request.

### Storage validation and ALTER COLUMN

Decode SQLite TEXT strictly for result cells and numeric checks. Malformed
UTF-8 is a conversion failure. Binary consumers still receive the bytes.
Untagged integer variants outside INT retain BIGINT values. This inference
does not recover the original type of all untagged variants.

ALTER must check the original type before replacing the catalog entry.
Converting text to an integer requires rewriting the stored keys, including
rows with leading zeroes. Rebuild within the existing DDL savepoint,
checking each value while copying and retaining row identifiers and identity
watermarks. Dependent indexes and foreign keys block this rewrite.
Constrained declarations, referenced tables and attached databases can
still require an explicit unsupported-operation failure.

At f843c9a the Go TDS benchmark on an M3 Pro measured median debug ALTER
times of 15.15 ms for 1,000 rows and 35.95 ms for 10,000 rows over three
runs of three iterations. Setup and MIN/MAX/COUNT validation were untimed.
No release baseline yet. SqlClient captures failed conversion details,
typed metadata, transaction rollback and rereads in a second session.
Live versioned comparisons are pending, including error chains and states.

### Rejected rows and materialized comparison keys

The direct TDS sink used to mark a failed cell as aborted, but the engine
only checked that flag on the next row. A NULL in the final non-null INT
column could leave partial ROW bytes followed by DONE. Check sink status
before publishing success, including parallel aggregate paths. A size
limit still permits buffered execution. Propagate encoder errors to the
caller so it can discard the pending response without replaying the query.

A NOT NULL catalog update alone allowed an invalid insert and exposed
that last-row failure. Apply nullability physically. In a local sqlcmd
reproduction, INSERT now yields 515 and SELECT on the same connection
reads the two original rows. Changing scale from 3 to 2 on 1.245 and
1.246 now yields one group and two matches for 1.25. Verify decimal
rounding modes, index dependency diagnostics and mixed schema transactions
against live versions. SqlClient seeds 5249, 7133 and 8903 compare direct
writes and ALTER for BIT predicates, grouping and text ordering.

### Column rewrite coverage and inventory evidence

At 4f97392 representation changes use a physical rewrite unless the change
is a checked integer range change or compatible variable-width widening.
The width checker is shared with DML. Fixed-width character and binary
targets pad on copy. Temporal conversion uses the storage function with
session date format. The SqlClient harness records ordered errors and
column metadata before and after two rejected ALTER statements. The local
diagnostics were 8152 for shrinking nonblank text and 241 for an invalid
date. Verify the error list on each release, including verbose truncation.

Classification remains partial. Test catalog collation propagation, ALTER
with nullable defaults and referenced tables, non-Unicode code pages,
custom constraints, regenerated keys, row versions, precision loss settings,
date range errors and unsupported conversion diagnostics. Audit type
legality independently of data, particularly empty and all-NULL sources.
Raw malformed UTF-8 is an internal storage test, not a T-SQL oracle case.

The FIFO report uses three CTEs, interval joins, partitioned windows and
exact DECIMAL costs. Local SqlClient seeds 7433, 11933 and 27017 each
generate 160 movements across four SKUs. A separate queue implementation
checks ordered receipt/dispatch splits, units, extended costs and cumulative
costs. Metadata checks cover DECIMAL(24,4) and DECIMAL(38,4). Compare
against live SQL Server before claiming parity. Negative balances, returns,
currency conversion and backdated corrections remain unverified.

### Schema conversion plans, ordering and quantified comparisons

Bind column conversion before scanning rows. This closes the empty-table
and all-NULL escape from unsupported conversions. Reject changing a
rowversion or creating one via ALTER COLUMN. Character input to a GUID
uses the normal conversion function and preserves its error. Unimplemented
pairs currently raise 50000. Check SQL Server's exact message ordering
and the full [ALTER type restrictions](https://learn.microsoft.com/en-us/sql/t-sql/statements/alter-table-transact-sql?view=sql-server-ver17)
against live versions.

GUIDs keep canonical UUID storage. Convert to a reversible comparison key
only for ordering, ranges and extrema. Convert selected extrema back after
window evaluation. SqlClient seeds 3733, 5857 and 10601 compare 192 keys,
including an individual bit in every byte, with the [SqlGuid comparator](https://github.com/dotnet/runtime/blob/main/src/libraries/System.Data.Common/src/System/Data/SQLTypes/SQLGuid.cs).
This is independent driver evidence, not a live database result. The Go
benchmark measured median debug times of 2.14 ms for GUID order and 1.26 ms
for equivalent integer order over 1,000 shuffled keys on M3 Pro (three
runs of ten reads). Investigate index use, duplicate output names,
alias shadowing, grouping sets and volatile TOP projections. Never store
the comparison key as the result value.

ANY and ALL reduce FALSE, UNKNOWN and TRUE in one subquery scan, with
explicit identities on empty sets. TOP rank keys resolve projection
positions before lowering into window expressions. Check collations,
volatile inputs, and correlated aggregate scope against SQL Server.

Extrema seeds 2633, 4099 and 8311 generate 60 local cases with GUID,
integer and numeric-looking text inputs. The optional 2022/2025 reference
records exact metadata. A failing case reduces by deleting argument tuples.
Earlier persisted SQL that invokes untyped extrema functions may require
rebuilding the definition. Verify generated columns and expression indexes
from old releases before advertising upgrade compatibility.

### Temporal promotion and scalar extrema

Resolve mixed temporal operands before evaluating comparisons, CASE,
COALESCE, set operators and scalar extrema. Follow the documented
[type precedence](https://learn.microsoft.com/en-us/sql/t-sql/data-types/data-type-precedence-transact-sql?view=sql-server-ver17).
The previous first-operand choice lost the clock in DATE/DATETIME2 CASE
expressions and let UNION emit two copies of midnight. Quantifier seeds
4373, 4567 and 11351 exercised 2,592 correlated integer truth values
with six operators, both quantifiers, empty inputs, duplicates and NULLs.
SqlClient checks the OEE report before, between and after three timestamp
precision changes within one transaction and after rollback. The second
shift includes two ten-minute intervals starting at 06:00 and 13:50.

For [GREATEST and LEAST](https://learn.microsoft.com/en-us/sql/t-sql/functions/logical-functions-greatest-transact-sql?view=sql-server-ver17),
retain the largest scale among operands of highest precedence. Applying
UNION scale reduction to DECIMAL(38,1) and DECIMAL(38,2) previously
rounded a winning 2.22 to 2.2. Verify result precision, integer capacity
and overflow behavior with live endpoints, including mixed MONEY inputs.

At 7d9eccf the DATE-to-DATETIME2 shortcut requires a typed DATE, style
zero, a canonical calendar-valid date and a supported scale. Otherwise
the general converter remains authoritative. SqlClient seeds 971, 2521
and 5843 cover 96 RPC calls with all eight scales and a one-tick offset.
The 1,000-row Go debug benchmark measured a median implicit comparison
time of 4.23 ms before and 0.82 ms after (M3 Pro, three runs of ten).
The same-type control measured 0.19 and 0.18 ms. Each read requires 500
matches. Repeat in release mode under controlled load.

Pending checks include DATE versus TIME incompatibility, implicit legacy
DATETIME tick conversion, offset normalization in set operations, mixed
temporal strings under session DATEFORMAT, and temporal predicates on
indexed columns. Local observations do not establish live parity.

### UTC key comparisons

SQL Server compares and indexes [datetimeoffset values in UTC](https://learn.microsoft.com/en-us/sql/t-sql/data-types/datetimeoffset-transact-sql?view=sql-server-ver17)
and retains the original offset for retrieval. At b768e20 explicit
projections, aggregate keys and newly declared columns and indexes carry
the UTC collation. Conversions in compound set operands reattach the key
collation. Rust checks include differently scaled operands in both orders
and a directory reopen with a composite unique index crossing midnight.

SqlClient seeds 6029, 7127 and 8221 shuffle six instants across nine
offsets (-14:00 through +14:00) with single-tick differences. Validate
the original local ticks and offset, DENSE_RANK, window partitions,
COUNT(DISTINCT) and duplicate insertion. Live comparisons remain pending.

**Legacy key upgrade (local evidence only).** Catalog initialization
now validates legacy datetimeoffset strings and rebuilds ordinary main
database tables with UTC ordering in the catalog transaction. ALTER and
upgrades share the same physical copy and index recreation code. Existing
UTC declarations skip the row scan. A duplicate instant in a unique key
aborts opening the database and rolls back the migration. Back up the file
and resolve conflicts with the original engine before retrying. Never
discard a row automatically. The legacy fixture checks reopening twice,
identity high water, duplicate rejection and rollback of rows and DDL.

During catalog initialization only, each physical copy suspends SQLite
foreign key actions on the initializing connection, restores its prior
setting on success and failure, then validates all main database foreign
keys after the last copy. Even a pre-existing orphan blocks migration.
Local tests cover cascade preservation and enforcement after rollback.
Ordinary ALTER retains the referenced-table guard.

**Pending.** Encrypted columns and qualified physical names are excluded.
Verify filtered and nullable keys, computed columns, cyclic and composite FK migrations, explicit
index collations, SELECT * and SELECT INTO independently. Measure startup
cost on large legacy files and validate against live SQL Server.

### Catalog transaction failures

Master bootstrap, database catalog initialization and the four cache
refreshes that own immediate transactions share one rollback guard.
A failed COMMIT may leave the transaction open. Roll it back explicitly,
surface cleanup errors and retain the guard for unwinding. A local deferred
foreign key failure at COMMIT verifies rollback of both DDL and inserted
rows, autocommit restoration and a retry on the same connection.
Principal refresh inside an existing transaction still belongs to its caller.
A pinned reader in DELETE journal mode forces a busy cache COMMIT.
The previous snapshot survives, another connection can acquire the writer
lock and a retry publishes the new cache. Injected I/O failures during
rollback remain pending. This is local storage evidence only.

### Group commit and automatic rollback

A three-request reproduction with a four-page SQLite quota returned three
errors but persisted request three. FULL ended the transaction on request
two. The writer now checks transaction ownership after each step, stops
before the next request if SQLite rolled back, and retires the connection
if transaction cleanup leaves it open. A statement-local ABORT still lets
independent siblings commit. Only successful committed operations count
towards write metrics and epoch advancement. Local tests exercise FULL,
ROLLBACK, ABORT, a deferred foreign key failure and retry. Pending work
includes physical I/O failures, partial statement effects under FAIL,
and end-to-end TDS error mapping.

The raw writer now validates the exact binding count before binding, uses
64-bit text/blob lengths, rejects oversized SQL and waits for SQLITE_DONE
before reading change counts. A cached missing integer parameter used to
repeat a previous insert. RETURNING can yield a row before autocommit fails.
Tests cover both at the writer boundary. Reachability through specific
drivers and other raw statement caches still needs verification.

### RPC declaration presence

Compiled SELECT and DML plans retain every declaration, including unused
ones. Validate supplied arguments on cache hits and before compiling.
Named arguments cannot fill another parameter by position. Explicit NULL
counts as present. Missing defaults route to ordinary evaluation. Ordinary
sp_executesql and compiled execution share name resolution and missing
argument error 8178. Local tests cover reordered names, missing first
argument, explicit NULL and persisted effects. Verify duplicate names,
extra arguments, mixed positional forms and defaults on live servers.

### RPC bindings and parameter type identity

The binding map assigns each declaration at most one argument, before
conversions and body execution. Compiled SELECT and DML reuse declaration
ordinals, including reordered named inputs. Unused declarations still
undergo type conversion on hits. Ordinary sp_executesql, scalar function
RPC and user procedure invocation use the same duplicate, excess, unknown
and positional ordering checks. Error numbers follow the
[Microsoft error catalog](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-8000-to-8999).
Their precedence, severity and state remain pending on live references.

Cache only declaration syntax. Resolve alias types in the active database
at execution and route alias parameters to ordinary execution until the
compiled plan tracks these dependencies. Reject duplicate declarations
and trailing statements. Never substitute a dbo alias for a missing
explicitly qualified schema. Local tests change an alias from TINYINT to
INT and drop it while reusing the declaration.

The typed SqlClient campaign invokes a procedure and sp_executesql with
reordered, missing, duplicate, unknown, NULL and valid retry inputs. It
records affected counts, typed rows and the first error triple. Local
checks require no rows on error. Live comparison remains pending.
Open checks include collation-sensitive names, OUTPUT and default
arguments, table types, and error order when multiple inputs are invalid.

### Prepared statement lifetime

Execution and release reject integers outside the handle width before
lookup. Missing statement handles report 8179. Reserve checked identifiers,
publish prepexec only after successful execution, and keep cursor
prepexec in the cursor registry. Local tests reproduced an oversized
identifier executing a different statement, a failed prepexec retaining
a callable handle, and a cursor handle reachable as a regular statement.

Inline TDS parsing previously resolved a handle before reset. Route reset
RPCs through reset-aware dispatch before lookup. A wire test covers both
reset flags in single and fragmented requests, checks error 8179 and uses
a primary key to prove the old INSERT did not run. This establishes local
consistency only. Verify pooled clients, reset with retained transactions,
handle lifetime across USE and exact reference errors on SQL Server.

### Local validation checkpoint for RPC and reset changes

At 8168c2c the locked workspace run passed 345 tests. Six local fixture
profiles passed 4,143 checks with 99 skipped. After the prepared handle and
reset changes at f6c06a0, 29 targeted Rust checks and seven performance
tests passed, as did strict workspace Clippy, 57 .NET tests, six Node tests
and the Go compatibility package. Repeat the full suite on the final tree.

One local unoptimized run of perf_zero_alloc_test recorded zero tracked
allocations in 2,000 warmed requests, 109,202 QPS in the 64-connection
pure OLTP TCP test and 70,786 QPS in the group UPDATE test. These are
single observations, without a matched baseline or external SQL Server.
They cannot establish regression magnitude or comparative performance.

### Pooled connection lifetime and retained transactions

A reset preserving a transaction must not promote a doomed transaction
from XACT_STATE -1 to +1 or silently change its isolation mode. Release
session application locks independently from transaction-owned locks.
Remove logical temporary table metadata on reset and retain only physical
names for cleanup after savepoint or full rollback. Otherwise a rollback
can re-expose the previous borrower's rows. Detach external SQLite
databases before forgetting their names, or retain the mapping while a
storage transaction still owns them. Five local reset tests cover these
failures, including a second lock contender. Verify isolation changes and
pooled reset variants against real engines.

### Bulk request boundary

A duplicate key on row two previously left row one in the caller's
transaction. Bulk packets now use the shared statement savepoint and
bound row assignment machinery. Preserve caller work, validate widths
before execution and advance the autocommit write epoch on success.
Local coverage includes custom identity increments, temporary tables,
UTF-16 limits, numeric overflow and explicit rollback.

[MS-TDS Bulk Load BCP](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tds/ab4a7d62-cd1f-4db1-b67d-ecae58f493e3)
requires terminal DONE. Validate completion before publishing any rows.
SqlClient 6.1.8 sent a four-byte zero placeholder with status zero in the
local mixed-value test. Accept this and the eight-byte form. Truncation
to exactly the same compact bytes cannot be distinguished. A malformed
request consumes the pending target. Wire tests exercise rejection,
unsolicited retry and fresh negotiation. Cross-database bulk targets are
explicitly unsupported.

At 8f07870, strict workspace Clippy, 142 targeted Rust tests and 57 .NET
tests passed locally. The SqlClient campaign records transaction state,
duplicate errors and persisted data across rollback and commit. Pending
work includes live reference comparisons, full workspace rerun, schema
changes between metadata and rows, identity-only and KEEP_IDENTITY
imports, trigger options, concurrent visibility, WAL replay and cancellation.

### Bulk and archive recovery decisions

- Pin negotiated bulk metadata through the write scope. SqlClient 6.1.8 sends an explicit identity column for KeepIdentity and omits it otherwise. Tested locally with custom seed/increment, stale DDL and default generation (57 .NET tests and six Rust bulk cases). One local 201-row explicit identity replay now matches a second engine including the subsequent generated value. Archive the payload in one transaction and omit standalone negotiation. Mixed batches, triggers and cross-session replay remain unverified.
- Parse every archive line before filtering. Reject malformed records, missing terminators, unreadable input and global sequence gaps (including older archives with out-of-order writes). Per-database log backups may skip intervening global numbers. Validate their database, ordering and final watermark before STOPAT filtering. Preflight archive input before replacing the destination. Local catalog, PITR and replication checks include concurrent append and torn-tail preservation of the target.
- Open risks include millisecond cutoff ambiguity, wall-clock reversal, SQLite commit vs archive publication, transaction grouping, cross-process writers, same-size edits, valid-prefix truncation before restart, and incomplete log chains. No SQL Server parity or crash durability inferred from local success.

### Transaction archive boundaries

Separate replay eligibility from write permission. SAVE and rollback-to-savepoint
must survive across requests even though they do not write rows. One journal
spans SQL batches, sp_executesql, bulk payloads and direct transaction controls.
Keep request scopes separate with GO and publish at the outer commit. Full
rollback discards pending requests. The initial local reproduction emitted
five records including the canceled insert and omitted BEGIN, SAVE and rollback.
The independent replay test now verifies one record, exact rows and zero
remaining transaction depth for SQL, RPC, direct controls and mixed DML/control.

Outstanding: an SQL text journal cannot reliably capture failed batches with
committed prefixes, generated values, cross-database changes, multiple outer
transactions per request or nondeterministic inputs. Investigate storage-level
commit records and crash-safe publication before claiming complete recovery.

### Backup publication and durable recovery state

Status is partial. Local checks cover file replacement, active storage names,
missing earlier log backups, repeated and overlapping ranges, a forced timestamp
tie, invalid snapshot metadata, NORECOVERY across reopen, and a replay error
after a successful prefix. These are PocketTSQL format and restart invariants.

- Stage full and log backups beside the destination. Sync the new file before
  replacement, sync the directory on Unix and advance the log watermark last.
  Encrypted backup scratch files have owner-only permissions on Unix.
- Record the global archive position on the private snapshot. Retry a backup
  if the archive advances during the copy. Apply only later sequences, using
  STOPAT as an inclusive upper time bound. Legacy snapshots with valid time
  metadata still allow a plain restore. Log replay and STOPAT require a new
  snapshot with an archive position.
- Persist waiting and applying states in master before exposing progress.
  Waiting permits additional logs or explicit recovery. An interrupted copy
  or failed replay requires starting again from a full backup. New connections
  receive 927 in either state. Restore and DROP serialize per instance.

Open risks include already-open connections, archive replacement or forks,
multiple processes, clock reversal, the window from SQLite commit to archive
publication, and non-atomic updates spanning master and user databases.
Crash tests should inject process termination at each durable transition.
A global position cannot identify a separate archive with reused numbers.

The crash_restore integration test kills a separate process after observing
the first replayed sequence in the destination file, before the delayed
second statement finishes. Reopening rejects access and recovery-only, then
allows a fresh full restore. This covers one interruption point on local disk.
It does not simulate torn sectors, power loss or interrupted master writes.

### Restore exclusivity, object binding and write eligibility

- A logical session pins its database before pool lookup. USE and reset acquire
  the next pin before changing connections. An attachment retains its pin
  until detach. Restore rejects active bindings with 3101 under the same lock
  that excludes new opens during replay. See the [SQL Server error catalog](https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-3000-to-3999?view=sql-server-ver17).
  Independent raw catalog connections, out-of-process users and DROP/recreate
  with retained handles still require additional lifetime coverage.
- Main and attached table lookups use one metadata decoder. Never fall back to
  dbo for a missing explicit schema or silently invent NVARCHAR for an invalid
  type. Attach errors propagate, including 927 during recovery. Operations
  that only mutate the current catalog reject foreign targets before the
  first side effect (50000, unsupported). See "Objects of another database".
- New synonyms store bracket-escaped components. The binder and execution
  paths share the parser. Old unescaped names that lost their original
  boundaries cannot be recovered automatically. Review and recreate legacy
  synonyms whose identifiers contain delimiters before using them for writes.
- Check actual attachment use during binding, including indirect synonym
  references. A shared compiled plan cannot depend on another connection's
  alias. The group writer conservatively avoids sessions with attachments.
- Direct DML, staged transactions and group writes share target metadata
  checks for CT, CDC, encrypted columns, disabled constraints, triggers and
  foreign keys. The former query against a nonexistent encryption table
  disabled all three tracking/encryption checks. Local evidence includes
  plan invalidation after enabling CT, encrypted column omission, distinct
  logical sessions, per-schema writes and warmed allocation tests.

Pending live comparisons include object error precedence, synonym behavior,
cross-catalog triggers, isolation and metadata visibility under concurrent DDL.

### Database lifetime and physical identity

Session and attachment pins exclude DROP and rename. The pool checks instance
identity and catalog epoch before reuse. The master catalog assigns a stable
storage key per database ID. Rename keeps the original files and memory URI.
Retired keys remain reserved to isolate old WAL handles. Ordinary user opens
require existing storage. DROP derives shard paths from catalog entries.

Legacy bootstrap backfills sanitized stems in a transaction. Duplicate stems
or reserved filegroup delimiters fail closed. Preserve a complete directory
backup before migration. Older builds derive paths from logical names and
must not open migrated stores after rename or key reassignment.

Local evidence covers active bindings, memory rename, name reuse, directory
restart, Unicode and punctuation collisions, and unrelated file survival.
Pending work includes crash injection between catalog commit and cleanup,
orphan reclamation, legacy migration fixtures, filegroup name collisions,
TDE file enumeration, checkpoint busy reporting and live SQL Server comparisons.

### Single-file backup boundary

Full backup checks the staged catalog before publication. Restore holds a
read transaction from validation through copy and rejects secondary filegroup
references before target creation or replacement. This limitation also applies
to memory catalogs declaring secondary groups. Full and log backup pin their
source during capture. Encryption follows the staged image's TDE state.

Partial support only. A future multi-file format needs a consistent cut across
all shards, per-file integrity and atomic restore publication. The local
backup_chain test covers preservation of a previous backup and both absent
and existing restore targets. Live parity remains unverified.

### Replication snapshot limits

Snapshot transport validates the complete name and base64 manifest before
installation. Replication and full backup share the active binding gate.
Encrypted exports and secondary filegroups are explicitly unsupported.
Stale requests must not reinstall older state. Acknowledgements are bounded by
the transmitted prefix. Local evidence includes Raft catch-up and failover.

Replica images use the batch publication protocol below. Raft state and user
databases remain separate stores. Compaction checks the committed position
before and after capture. Concurrent local writes that precede log publication
still require a consistent snapshot barrier.

### Checkpoint identity and shutdown

Passive checkpoint resolves persistent storage keys and never creates missing
files. Shutdown reads SQLite's busy result without waiting on active readers,
retains the WAL on contention and reports incomplete checkpoints to the server.
The local lifetime test covers renamed storage and a pinned reader followed by
a successful retry. Separate shard checkpoints and abrupt-process restart
under outstanding readers still need dedicated verification.

Legacy fixtures now verify preservation of ordinary data, transactional
rollback on colliding legacy names and rejection of missing identity rows
after migration. The first migration still assumes the master storage table
was never created if the entire table is absent. Recovery from deletion of
the whole table requires independent evidence of the original mapping.

### Replica image publication

The follower stages each supplied database under a fresh physical identity.
It checks every image and excludes active bindings across the target set.
A single master transaction publishes all storage keys and the database
cache. A failed validation, busy target or aborted mapping update leaves the
old set intact. Tests exercise both storage modes and reopen after a late
injected SQL failure. The API replaces only supplied databases.

Unverified boundaries include power loss and synchronization with the Raft
state store. Superseded directory files and staged files left by a failed
commit require safe reclamation. Replication still needs an explicit policy
for omitted databases and compatibility metadata.

### Raft log agreement and follower recovery

The follower verifies term ordering, contiguity, payload consistency and the
committed prefix before merging a batch. Empty heartbeats establish agreement
only through the previous log index. Persistent counters use checked signed
storage conversions. Invalid rows, missing log positions, failed writes and
failed commits are errors. Failed persistence suspends participation.

Inbound RPCs serialize vote changes, image installation and committed SQL
execution. A persistent node records pending work before touching databases
and clears that marker when it saves the resulting applied position. The
marker covers uncertainty between the user data and Raft commits. On an
interrupted application or mismatched committed and applied positions, startup
refuses to participate. Recover from a consistent copy of both stores. Deleting
the marker alone can cause duplicate writes or lost data.

Local tests inject a late log insert failure, invalid signed values, corrupt
payloads, a gapped suffix and TCP retransmission followed by an invalid write.
They verify rollback, a single visible insertion, the unchanged applied
position and startup refusal. Automatic repair, abrupt power failure,
replica read isolation during failed batches, leader writes before quorum,
deterministic replay of session-dependent SQL and persistent stores paired
with volatile databases remain open. These tests do not prove consensus
safety or SQL Server parity.

### Leader write and local commit boundaries

Replicated autocommit INSERT, UPDATE, DELETE and MERGE requests composed of
DML and local declarations use an internal SQLite transaction. The SQL batch
and sp_executesql paths share this boundary. Bulk payloads use it after
negotiation. The writer coordinator cannot move a write to another connection
while this transaction is open. Standalone explicit COMMIT, transaction
manager commits and simple batches ending in COMMIT vote after materializing
staged writes. A rejected explicit commit requires rollback.

The leader persists a pending marker during a vote. For these guarded paths,
it advances last_applied only after the engine confirms the SQLite commit.
Lost quorum suspends participation because the distributed outcome is
uncertain. The local rollback alone cannot prove a proposal never reached a
different majority. Recovery currently requires consistent stores.

Evidence includes an unreachable peer, attempted subsequent writes, pending
state reload, rollback on rejected votes, replay of successful savepoints
and suppression of standalone NOEXEC, PARSEONLY and SHOWPLAN DML.
Outstanding work includes arbitrary mixed batches, DDL, procedures, triggers,
identity and snapshot bookkeeping on abort, visibility under concurrent
readers, mode changes inside batches, and atomicity between the optional
archive, the Raft store and local data on I/O failure. Local SQL replay
does not establish SQL Server equivalence.

### Journal execution context and restore boundaries

Persistent SELECT INTO participates in write classification. Dispatch and
journal admission share the top-level execution mode rules. An implicit
transaction start needs a recorded BEGIN because the session option can
arrive in a separate request. Recorded requests restore their entry modes
and clear skipped execution before the next request in a transaction.

Restore resets connection state between committed entries. Both STOPAT and
log restore check for embedded statement errors, unfinished transactions
and pending bulk input before advancing the cursor. Restore sessions reject
USE switches before opening another database. Raft applies the same entry
completion checks. A failed restore remains unavailable pending a fresh
restore. This check alone cannot undo an earlier autocommitted statement.

Local tests cover two writers, separate mode changes, implicit BEGIN,
duplicate keys followed by results and unfinished transactions. Pending
work includes cross-database qualified writes, arbitrary session settings,
nested control flow, partial entry failure on followers and crash-safe
coordination of data with replay positions. Live verification is pending.

### Replay failure atomicity

Local DML batches use the same private storage boundary for replay and
leader voting. Archive replay updates the restore position inside that
boundary. A stale position test rejects the update after INSERT and verifies
that a subsequent valid attempt leaves exactly one row. Replay stops on
uncaught statement errors before a later COMMIT and rolls back unfinished
transactions. Tests retry failed entries on the same session across GO,
duplicate keys and missing COMMIT.

For a single explicit transaction with a terminal outer COMMIT, restore
advances its position in that transaction before the storage commit.
The stale-position retry test covers nested BEGIN and GO as well. The
classifier shares the leader's statement checks but excludes trailing
queries that could fail after COMMIT. Transactions with trailing queries, DDL,
mixed transaction boundaries, identity allocation and the separate Raft
applied index require further crash and retry testing. Leader-side capture
of partially successful statements needs a policy for preserving actual
effects without replaying failed SQL.

### Interrupted follower apply

A persistent follower saves a fresh attempt ID together with its pending
Raft prefix before applying any SQL. Entries execute sequentially. Each
database records a receipt on its last entry in the group. The receipt
binds the attempt, ordered entries (term, index, local flag, database and
SQL) and final database index. Local DML and terminal transactions store
this receipt in the same SQLite transaction as the rows. Mixed batches, including
CREATE DATABASE followed by USE, run without attesting to their completion.
They suppress later receipts in the same group so an interrupted group
still requires manual recovery.

Startup validates the log and checks every required receipt before updating
last_applied and clearing pending state in one Raft store transaction.
It never retries uncertain SQL. Missing evidence, modified SQL, stale
attempts, pending leader votes and snapshot interruptions still require
explicit recovery. This assumes the original coherent data directory and
serialized application. Receipts cannot validate external data changes
or separately restored files. Tests reopen both stores after simulating an
interruption with two databases. A subprocess test aborts the final
Raft metadata write, exits without closing SQLite, restarts the node and
retransmits the RPC. Power-loss injection, large batch cost and leader-side
recovery remain open.

### Grouping sets and reporting windows

Status is partially compatible, with live SQL Server comparison pending.
The parser expands ROLLUP prefixes, CUBE subsets, explicit alternatives
and their products without deduplicating requested groups. It checks the
32-expression and 4,096-group limits before multiplying sets. See the
[GROUP BY limits](https://learn.microsoft.com/en-us/sql/t-sql/queries/select-group-by-transact-sql)
and [GROUPING_ID bit order](https://learn.microsoft.com/en-us/sql/t-sql/functions/grouping-id-transact-sql).

The binder distinguishes source-row evaluation from group output. Omitted
keys retain their types, become nullable and contribute to the mask in
argument order. Aggregate inputs retain source values. A nested query owns
its grouping state. Branches share compatible numbered slots with the same
parameter origin. Nested UNION ALL terms avoid SQLite's flat compound limit.
Grouping expansion precedes analytic windows, DISTINCT, ranking and TOP.

Local evidence includes the following tests.

- `grouping_semantics` covers all 4,096 masks of a twelve-key single-row
  cube, genuine NULLs, empty inputs, grouping products, repeated sets,
  HAVING, hidden sort keys, TOP, ties and cumulative windows.
- `analytics_grouping_masks_nullable_keys` runs in the differential corpus.
- `GroupingCampaign.cs` uses SqlClient with seeds 1291, 6977 and 17443,
  each with 120 shuffled source rows. LINQ computes the expected dimensions,
  counts, decimal balances and sums. The typed oracle records schema and
  values for comparison with a configured reference.

Open work includes collation-aware key equivalence, ambiguous qualifiers,
correlated references to omitted keys, repeated volatile expressions,
window nesting errors, duplicate output names, DISTINCT with windowed TOP,
metadata under different compatibility levels and the cost of rescanning
large inputs per group. Independent structural limits on SQLite statement
size, expression depth and parameter count can still reject large queries.
The local models do not prove SQL Server parity.

### Ranked TOP after projection

Two local failures exposed an ordering error in the binder. Adding ROW_NUMBER
before DISTINCT preserved duplicates, and sorting on a projected window nested
one window inside another. Rank ordinary queries and expanded grouping sets
over completed rows using positional keys. Keep hidden sort expressions out of
the public result, reject unprojected DISTINCT keys, and restore duplicate
labels only after filtering. Unordered TOP has no guaranteed row order.

Pending live verification includes typed metadata, explicit collations,
correlated queries, set operands and parameterized plans. Measure temporary
storage and latency for large ranked inputs. The analytics corpus now includes
a duplicate-heavy WITH TIES query with deterministic outer ordering.

### Scalar subquery cardinality

SQLite previously selected the first row silently. A two-row result starting
with NULL reproduced the problem. Bind an ordinary scalar subquery once and
check its completed relation, after TOP, DISTINCT, windows and set operations.
Count rows including NULL and inspect at most two output rows. Empty yields
NULL, singleton yields its stored value, and a second row raises 512. Reject
multiple columns at bind time (116). TOP now uses the same expression path
instead of counting a separate evaluation. A source-free query without
grouping sets has at most one row. EXISTS, IN, XML and JSON have their own
contracts and do not use this check.

Track correlated execution cost and SQLite nesting limits. Verify late errors
in streamed result sets, trigger effects, active transactions with XACT_ABORT,
and the error number, severity and state against live SQL Server.

Run `python3 scripts/benchmark-scalar.py` for the isolated SQL shape. On
SQLite 3.53.1, 50,000 correlated primary key lookups took a median 6.40 ms
unchecked and 9.01 ms checked (20 alternating measured runs after warmup).
This is a local cost estimate without PocketTSQL binding or TDS. Before
eliding the check for indexed lookups, prove uniqueness under the comparison's
actual conversions and collation, including joins and schema invalidation.

### Comparison domains and generated names

A quantified subquery captured the caller's __quantified.__item reference.
That selected every row including NULL. Generate private relation and column
names outside caller references and decline planner aliases already in use.
The local regression checks both SELECT and the surviving rows after DELETE.

At the precision boundaries of REAL and FLOAT, the binder, conversion UDF
and native semi-join disagreed. Convert numeric operands to the selected
approximate type before comparing. REAL conversion goes through the checked
single-precision value representation. Decline direct native comparisons
that need coercion, including generated semi-join keys and their scan filters.
Exact-only predicates must retain exact precision.

Live verification remains pending for mixed numeric membership and rounding.
Measure the native fallback cost on heterogeneous joins. Audit type inference
for literals, REAL arithmetic intermediates, double rounding, mixed character
collations and conversion errors before widening native eligibility.

### Join key precision

Planner timestamps now use 100 ns ticks relative to the Unix epoch. A
microsecond key collapsed adjacent DATETIME2(7) samples and doubled the
self-join result. Test pre-epoch instants, equal UTC values at different
offsets, grouping and ordering. TimestampTicks is a new serialized statistics
variant. Legacy TimestampMicros histogram entries cannot supply the lost
digit. Refresh statistics to rebuild those estimates from stored data.

Run PQL_JOIN_ROWS=1024 cargo test -p pockettsql-server --test join_key_domains
mixed_numeric -- --nocapture for an embedded debug-build probe. Each timing
is the median of five warm runs with exact row checks. Mixed DECIMAL/FLOAT
queries took 2.63–3.15 ms on this host vs 3.12 ms for the default FLOAT join.
Hints are requested, not proof of a physical algorithm. The mixed domain can
fall back to SQLite. The FLOAT loop hint took 832 ms. Verify release builds,
actual plans and larger workloads before drawing performance conclusions.

### Exact comparisons across scales

An alignment overflow compared only signs, so a DELETE matched all three
ledger entries instead of one. Align the coefficient with fewer fractional
digits by checked multiplication. An overflowing product lies outside the
entire representable range of the other coefficient. The planner now uses
the same comparison for integer and decimal keys, with canonical hashing
for trailing zeros. Numeric equality ignores insignificant zeros. Verify
scale separately through metadata and unscaled wire values.

The local digit-padding check covers all 1,521 ordered scale pairs for six
coefficient pairs of both signs. The SqlClient workload checks surviving
rows and captures exact values for a future live comparison. Verify existing
indexes with computed columns and mixed-scale data on upgrade. Further
work includes mixed approximate ordering, preexisting statistics, and
comparison behavior in other client paths.

### Native key eligibility and client checks

The mixed-predicate guard initially excluded INT/DECIMAL from native hash
joins. The existing plan assertion caught this regression. Retain native
comparison for exact integer and decimal domains now that their equality,
order and hashing agree. Continue to route approximate conversions through
the binder. GUID keys retain their stored bytes and use the shared SQL Server
permutation for ordering. Compare the joined order for three hints and three
seeds against SqlGuid through SqlClient.

CrossScaleRpcComparisons reuses a typed command for seeds 43, 2027 and 8009.
For each of 39 complementary scale pairs, exercise two signed random values
and an equal pair, including zero at the scale endpoints. Compare order, IN
and BETWEEN with BigInteger arithmetic (351 calls). These local models are
independent checks, with live differential evidence still pending.

### Text keys across native and SQLite execution

Native joins previously reduced every declared collation to a single case
flag. Case-sensitive keys retained trailing spaces, Turkish I folded as Latin
I, and accent-insensitive comparisons retained accents. DISTINCT also
discarded the source collation after projecting a column. Carry the resolved
Collation through native plan metadata, scans, grouping, comparisons, joins,
ordering, statistics and direct projections. Keep the collation-specific
LIKE matcher separate from equality padding and parse escape syntax before
folding. Older stored LIKE expressions still accept integer flags.

For directly resolved columns, reject conflicting comparison domains before
forming a native join or performing a write. Single-table DML previously
lacked target alias metadata, and multi-table DML discarded it before
binding WHERE. The local tests exercise explicit overrides, rejected writes,
five text domains and repeated join hints. The SqlClient campaign additionally
checks parameterized patterns and persisted survivors within the connection.

Partial coverage only. Collation labels still need to propagate through
derived expressions, subquery projections, CTEs, views and TDS metadata.
Test database defaults and conflict severity/state live. Verify Unicode
combining sequences, locale-specific weight tables, character ranges, CHAR
padding and non-Unicode code pages. Regenerate old text statistics for
updated frequency estimates. Existing SQLite index comparison functions
remain unchanged. Hints do not establish physical plan selection.

### Projection metadata and subquery comparisons

A renamed Turkish text column in a wildcard CTE matched I with i instead
of dotless ı. The binder kept JSON flags by position but recovered text
semantics from base table names. BoundQuery now carries both properties
by output position. Derived relations associate them with their exposed
names. Membership and quantified comparisons consult the inner projection
before choosing comparison keys. Only FOR JSON materializes a flag vector.

Local checks cover renamed columns, correlated and independent subqueries,
and DELETE survivors. The SqlClient campaign includes five collations.
Live SQL Server 2022 and 2025 checks remain pending. Mixed set operands,
explicit inner collation precedence, views and computed results still
need separate verification.

### Equality of national text

`nvarchar` columns are stored with the order that the server gives national
text. In it some characters equal two or three letters (`ß` and `ss`, `æ` and
`ae`), for `=`, grouping, `DISTINCT`, set operations, unique keys, `LIKE`,
`CHARINDEX`, `REPLACE` and `CHECKSUM`. A character is never matched in part.
`varchar` text keeps them apart.

Limit: a database file made by an earlier version keeps the declaration of its
columns. Its comparisons are right, but they do not use an index on such a
column, and a unique index still keeps `ß` and `ss` apart until the table is
made again.

### Dates and text

Text that meets `datetime2(n)`, `datetimeoffset(n)` or `time(n)` has all seven
digits; it is not rounded to the digits of the column. The values of an `IN`
list or a simple `CASE` meet the first operand one by one, each by the types of
that pair, when they have different types.

### Set-operation collation precedence

A literal on the left of UNION caused SQLite to use its default comparison
even when the right column used Turkish_CI_AS. Resolve each string result
by position before generating either operand. Carry explicit precedence
through compound expressions, derived relations and CTEs. Reuse
the positional conversion wrapper when a branch must adopt a different
collation. Membership uses the same precedence rule.

The embedded matrix exercises 24 permutations and the SqlClient campaign
checks 80 result cardinalities. Equivalent spellings need not have a
stable representative. Conflict numbers and states, UNION ALL with
incompatible implicit labels, and nested expressions still need live
verification. Equal-priority incompatible names currently fail during
binding even where a later COLLATE might resolve them.

### Ordering by a hidden text key

ORDER BY appended a default comparison to direct column references when
the key did not appear in the result. This reversed the order of Z and a
for a BIN2 column. Preserve the bound column comparison for direct names
and qualified references. Local fixtures cover base tables, derived tables,
CTEs, TOP, WITH TIES, DESC, explicit overrides and OFFSET/FETCH.
Computed sort expressions still need explicit propagation of their result
collation. Live ordering checks remain pending.

### Single-source computed text

CAST of Turkish text selected ids 1 and 2 instead of 1 and 3. Track the
source of character casts and single-source text functions through nested
expressions. Use the same source for explicit precedence, output metadata
and the comparison attached to the lowered value. OrderScope keeps input
aliases and relation metadata available when binding hidden sort keys.

Local coverage includes 35 embedded and 28 SqlClient checks for CAST,
CONVERT, LEFT, RIGHT, SUBSTRING, nested LTRIM/RTRIM and REVERSE. Live
verification remains pending. Source tracking does not verify the character
mapping in UPPER/LOWER, supplementary character handling, multi-source
expressions, correlated outer sort references or user-defined type aliases.

### Locale-aware UPPER and LOWER

Direct evaluation in the native planner mapped Turkish i to I. The SQLite
functions had separate locale rules and allocated vectors per character.
Both now use Collation::map_case. The planner resolves the input slot for
collation inheritance separately from the value slot. The SQLite functions
keep the existing integer locale argument for persisted expressions.

Direct evaluator, embedded and parameterized SqlClient checks cover both
Turkish comparison modes, nested calls, NULL and trailing spaces. Live
SQL Server and wider Unicode version-specific casing checks remain open.
Audit CHARINDEX next. Its native implementation lowercases both arguments
unconditionally and casts positions without checking the output range.

### CHARINDEX search domain and output width

Both execution paths lowercased inputs before locating a substring.
This found a lowercase a at position 1 in BIN2 text Aa. They also counted
Unicode scalars for every locale and reported INT for MAX sources.
Use one streaming prefix matcher with original offsets for text and bytes.
Use UTF-16 units for non-SC text and scalar positions for the supported
UTF8 collation. The binder resolves collation precedence and the declared
source type selects INT or BIGINT. Native planning admits a literal search
in a column with an optional integer literal start. Other forms use the
binder. Older two- and three-argument UDF calls retain the default locale.

Local evidence includes 4,096 seeded BIN2 comparisons with an independent
UTF-16 slice model, binary and text boundaries, native evaluation, and
typed RPC reads. Live SQL Server checks remain pending, especially empty
patterns, NULL starts, mixed binary/text conversion, 8,000-character
pattern limits, code pages, supplementary characters and locale expansions.
REPLACE still uses divergent ASCII-only and exact substring matching.

### REPLACE write correctness

An UPDATE of a BIN2 value AaaA stored zzzz instead of AzzA. SQLite used
ASCII case folding while the native executor used exact Rust replacement.
Both now visit non-overlapping matches with the same prefix matcher used
for CHARINDEX. Source byte offsets preserve unmatched spellings and spaces.
Result type uses all three argument types for Unicode promotion and the
first for MAX. Bounded output stops at the applicable width during emission.

The native path handles a source column and literal pattern and replacement.
The binder resolves other forms. Legacy three-argument SQLite expressions
have no type or collation argument and retain a default, unbounded domain.
Check persisted generated columns and existing indexes before upgrading.
Local tests cover written values, typed RPC results, bounded/MAX expansion,
and 4,096 seeded BIN2 comparisons against Rust substring replacement.
Pending live checks include return metadata, mixed collations, legacy code
pages, binary conversion, NUL, pattern limits and supplementary characters.

### ALTER COLUMN comparison metadata and reopening old catalogs

Changing a text column to BIN2 left its old case-insensitive catalog
entry in place. After reopening, DELETE targeting a removed both a and A.
Bind the target collation once, include it in rewrite eligibility, persist
it in the same DDL savepoint and reload metadata for later actions.
On catalog initialization compare ordinary unencrypted text columns with
SQLite's declared column metadata. Repair stale catalog labels in the
catalog transaction. Do not infer a SQL collation from SQLite BINARY.

The reopen test injects legacy metadata, checks the persisted correction,
then verifies survivors on a second open. This does not recover past writes.
Generated expressions, encrypted columns and indexes containing embedded
older expressions require separate checks. Measure startup on large schemas.

### Bind schema expressions against column comparison metadata

A BIN2 source Aa produced persisted xx and virtual position 1 instead of
Ax and 2. DDL built scopes with types and names but without collation.
DdlScope now carries labels from declarations or current catalog columns
for computed expressions, checks and index filters. BoundColumn supplies
both the storage declaration and catalog metadata. ALTER uses the current
catalog after each action instead of maintaining a second column list.

Local tests reopen a newly created indexed table, check virtual and stored
values, exercise CREATE and ALTER checks, and verify filtered uniqueness.
Existing generated SQL that embedded a default label or an old UDF call
cannot infer the original T-SQL from the result type alone. Migration of
those expressions and their dependent indexes is still pending.

### Schema dependencies before ALTER

Changing a source collation left old comparison names embedded in generated
expressions. Inspect delimited references in binder-emitted SQL for computed
columns, CHECK constraints, index filters and statistics filters before a
rewrite, DROP or metadata-only type widening. Use the existing dependency
error path (4922) before changing data. Test literal names separately.
Azure SQL Edge reports a preceding 5074 diagnostic for a computed dependent.
The full SQL Server error sequence, quoted legacy SQL and dependency rules
for other object kinds still need verification.

### Explicit comparison precedence through projections

The full workspace exposed a false 468 conflict in a metadata import
using CROSS APPLY and UNION ALL. Relation registration discarded the
explicit label while retaining the name. Resolve name and precedence
together for comparisons, membership and subsequent projections.
An Azure SQL Edge probe joined a and á via an accent-insensitive derived
column and returned four pairs. This is additional evidence only.
Repeat on SQL Server 2022 and 2025, including conflicting explicit labels.

### Computed column catalog source

CREATE lost the expression and ALTER stored the Rust Debug form in a
default field. Capture the original expression token span in ColumnDef
and store it separately in the catalog. Read persistence from the
physical generated column kind, including on older databases. A missing
legacy source remains NULL. Existing physical expressions and data are
unchanged. Query both definitions after reopening the database.

SQL Server may normalize whitespace, brackets and function names.
Original source retention does not reproduce normalized display text.
The dependency flag still needs semantic inference. Legacy expressions
with missing source must not be migrated as AS (NULL).

### Migration preflight for computed definitions

Migration used AS (NULL) for absent definitions. DDL emitters now return
Result, and dry runs and assessments surface missing source. Before replacing
an existing database, instantiate the base schema in a fresh in-memory
engine so unresolved expressions fail before DROP. Propagate failures
setting compatibility level. The test keeps a sentinel row through missing,
blank, malformed and unresolved definitions, then exercises a valid replace.

The preflight adds work only for existing replacement targets beyond DDL
rendering and parsing. It does not make the subsequent data load, indexes,
constraints, modules or multiple database replacements atomic. Verify
large models and failures after schema creation separately.

### Supplementary units and LEN

The old resolver mapped Latin1_General_100_CI_AS to a UTF8 collation.
Keep ordinary, SC and SC_UTF8 labels distinct across storage, comparisons
and length inference. LEN and CHARINDEX share the decision to count UTF-16
units or scalar positions, and the declared MAX input selects BIGINT.
Binary LEN ignores trailing 0x20. Keep the original one-argument LEN UDF
available to avoid changing the meaning of legacy indexed expressions.

Azure SQL Edge returned 3, 2 and 2 for both LEN and the position of x
in 😀x under these three labels. It rejected the historical shorter
Latin1_General_100_CI_AS_UTF8 alias with 448. PocketTSQL still accepts
that alias for older databases. Older ordinary declarations previously
collapsed to the same alias cannot be distinguished automatically.
Other locales, unknown-name validation, legacy indexes and version-specific
support need live verification. Test SC_UTF8 on SQL Server 2019 and later.

### Reopen timing sample

On this development machine at 87c1491, 11 debug opens of 100 tables
with 20 columns each had medians of 82.16 ms for INT and 87.13 ms for
Turkish NVARCHAR. This includes engine catalog initialization during
other test activity. It is a local workload comparison, not a before/after
measurement of the repair pass or a release performance claim.

### Offline import publication

Live TDS and BACPAC imports used to drop an existing database before
committing individual loads. Both now build a private file-backed instance
per database. After loading, requested verification and finalization, SQLite
backup copies the completed image in bounded page batches. The replica image
publisher checks integrity and switches storage and compatibility level in
one master transaction. A verification mismatch aborts publication. Existing
non-strict warning policy still applies to optional indexes and modules.

Local checks cover duplicate keys after a committed batch and reopening the
old target, verification failure, a pinned reader, replacement and level 140.
The destination must be offline. Separate instances do not share session
pins. Multi-database jobs publish independently. Budget disk for the old
image, scratch database and staged copy. Pending work includes reclaiming
retired storage safely, crash injection during publication, large import
benchmarks and live SQL Server 2022 and 2025 source runs.

### DATALENGTH domains

Native evaluation previously formatted values as text. It now requires a
resolved column and uses the declared type. Composed expressions go through
binding. MAX inputs use BIGINT in both paths. Tests cover trailing spaces,
UTF-16 surrogate pairs, single-byte versus UTF-8 é, binary zeroes, NULL,
joins and SqlClient typed reads. Legacy one-argument ANSI expressions retain
their old byte convention pending schema migration. Lossy code page conversions
and unsupported collations still require independent validation.

Open discrepancy on Azure SQL Edge only so far. DATALENGTH of DECIMAL(38,0)
at 0, 2^32, 2^64 and 2^96 returned 5, 9, 13 and 17. The local precision-based
rule returns 17 for all four. Check SQL Server 2022 and 2025 before changing
the decimal matrix. Preserve declared catalog widths separately.

### SUBSTRING slicing and metadata

Use binder lowering for all SUBSTRING expressions. The independent native
evaluator converted binary values to strings, discarded negative lengths
and lost the declared result domain. The storage function now clips
one-based intervals using widened arithmetic and scans text without building
a character array. Binary values retain every selected byte. SQL Edge probes
informed constant-width caps for single-byte, UTF-8 and supplementary
character collations. SqlClient checks type, capacity and payload.

Non-SC slicing that would return an isolated UTF-16 surrogate reports
40510 because Rust strings cannot carry it. This remains a compatibility
gap. Stored legacy expressions without a collation argument retain scalar
positions. Check 2022 and 2025 metadata, large index overflow semantics,
profile-specific arity and the cost of bypassing native expression plans.

The manual string_slice_perf test materializes and verifies 8192 slices of
512-character ASCII input, once directly and once with a self join. Local
debug medians in microseconds after warmup over 11 runs were 51565 and 9946
at 2a62773, then 8952 and 11225 at ac1ed5c. Resolving the SC flag once in
the binder and checking only the relevant ASCII prefix gave 6267 and 8391.
These results cover short prefixes only and are not release throughput claims.

### LEFT and RIGHT

Both functions now bind their result capacity from the source and constant
count, with implicit VARCHAR for binary and numeric inputs. Default CP1252
byte decoding is shared with TDS. RIGHT counts trailing spaces when finding
the suffix. The native evaluator no longer suppresses negative lengths.
Regression checks cover 536 versus 537, supplementary characters, result
metadata, binary conversion and MAX length propagation. Legacy two-argument
storage functions remain available for previously compiled schemas.
Verify non-default code pages and implicit temporal and floating-point text
formatting separately. Native join costs for LEFT and RIGHT remain unmeasured.

### Repetition domains

SPACE and REPLICATE used an arbitrary count cutoff that silently lost MAX
data and could allocate the entire repeated input for a bounded result.
The binder now distinguishes constant capacity, runtime count and MAX.
Bounded repetition emits only whole copies within 8000 bytes, counting
UTF-16 units for NVARCHAR. An Azure SQL Edge probe returned 7998 bytes
for both REPLICATE('abc',3000) and REPLICATE(N'abc',3000). Typed checks cover
capacity, binary input and a MAX payload above 100000 characters.

PocketTSQL currently requires a contiguous scalar allocation. REPLICATE
rejects output over 64 MiB of internal UTF-8 with error 701 before allocating.
Streaming MAX values and migration of legacy two-argument expressions
(which lack input type information) remain pending. Validate TDS results,
dynamic expressions and large counts against SQL Server 2022 and 2025.

### STUFF domains and clipping

STUFF formerly formatted binary inputs as hexadecimal or GUIDs and always
advertised NVARCHAR(MAX). Binding now tracks both input widths, MAX
propagation, source collation and literal positions. The storage function
uses the same character boundaries as SUBSTRING and the same bounded
output builder as REPLACE. A NULL replacement deletes characters. Deleting
the entire input yields an empty string, distinct from an invalid position.

Local cases include binary text, deletion beyond the end, bounded expansion,
mixed Unicode inputs, MAX promotion and supplementary positions. SQL Edge
probes informed the metadata examples. SQL Server 2022 and 2025, mixed
collation precedence, code pages other than CP1252 for binary inputs and
legacy stored expressions without domain arguments remain pending.

### CONCAT and CONCAT_WS

The native join evaluator returned NULL for a NULL separator while storage
used an empty separator. Both previously reported NVARCHAR(MAX). Binding now
resolves capacity, Unicode promotion, binary inputs and collation before
using the shared bounded text builder. NULL elements disappear and empty
elements retain their separators. The local suite covers joins, 254 versus
255 arguments, exact typed SqlClient values and non-null metadata.

SQL Edge informed expected results. Live 2022 and 2025 remain pending.
The 64 MiB contiguous scalar budget applies to MAX concatenation. Legacy
stored expressions lack binary type flags. Temporal and approximate numeric
formatting, mixed code pages and native plan performance still need review.

### Numeric projections across joins

The native evaluator converted exact values through f64, ignored ROUND's
third argument and used unchecked signed absolute value. Numeric functions
now take the binding path before projection. BIGINT ABS checks the minimum
value before SQLite can raise a generic error and respects the arithmetic
session policy. SIGN preserves decimal scale with room for a whole digit.
ROUND converts both control arguments to INT before evaluation.

The typed numeric_projection workload checks negative values beyond 2^53,
truncation versus rounding, BIGINT signs and a caught 8115 with state 2.
SQL Edge probes exposed INT overflow for both ROUND arguments. Pending
checks include SQL Server version-specific decimal metadata, POWER domain
errors and approximate rounding extremes. The performance effect of
falling back for these numeric join projections remains unmeasured.

### Conversion eligibility for native plans

Native CAST and CONVERT previously narrowed with Rust casts, rounded
decimals through floating point, ignored string widths and swallowed
arbitrary errors in TRY_CAST. Only a resolved integer column whose entire
domain fits the target can now bypass binding. Binder and planner share the
same widening predicate. A TRY_CAST cannot prove a NOT IN operand non-null.
Statistics no longer estimate cast constants by stripping the cast.
Tests include 2^53 + 1, narrowing overflow, failed conversions in COUNT
and NOT IN, string truncation and equivalent joined projections.
Measure native eligibility changes on cast-heavy workloads. Pending work
includes exact large literal inference, binary conversions and live parity.

### Binary and character conversions

CAST and CONVERT now bind through one path. The old special cases skipped
target widths and interpreted default VARCHAR bytes as UTF-8. Binary input
now carries a source tag into conversion. Style zero uses CP1252 or
little-endian UTF-16 with zero extension of an odd byte. Hex styles clip at
whole-byte boundaries. Fixed character outputs pad after conversion. The
default ANSI encoder is shared with TDS. NULL style propagates NULL and
invalid style argument types fail during binding.

Rust and SqlClient regressions cover round trips, truncation, padding, odd
bytes and style errors. SQL Edge provided local examples. Legacy stored
byte UDFs have no width metadata. Verify code pages other than CP1252,
isolated surrogate handling and live SQL Server 2022 and 2025 separately.

### Numeric tokens and native integer operators

Binding, native evaluation, plan inference and histogram key extraction
share numeric literal parsing. Whole numbers outside INT are exact decimals.
The signed INT minimum is handled before negation. Native arithmetic now
requires INT or BIGINT operands, uses i128 intermediates and checks the
result domain before any outer operation. Other arithmetic follows binding.
A join and single-table regression covers 2^53 + 1.5, the signed limits,
a masked intermediate overflow and decimal division. SQL Edge showed a
second discrepancy in decimal precision derivation for integer literals.
Validate SQL Server metadata and separately audit fast parameterization.

### Decimal arithmetic domains and rounding

Bind precision and scale once for the five binary decimal operators. Preserve
the distinction between an integer token and an explicitly typed INT operand.
SQL Edge reported decimal(14,6) for CAST(7 AS DECIMAL(10,2)) / 2 and
decimal(21,13) with CAST(2 AS INT). The corpus now checks both values.
Round the full product directly to the bound scale before checking precision.
Tests cover positive and negative ties, a value just below a tie and overflow.
The typed client checks result metadata. SQL Server 2022 and 2025 validation
remains pending. Audit unequal-scale addition and remainder near the i128
limit, mixed approximate and money types, and parameterized plan reuse.

A separate formula check against SQL Edge result metadata matched 180/180
ordered operand and operator combinations from decimal domains (38,2),
(38,38), (12,6), (35,0), (22,16) and (38,0) using typed NULLs. This checks
the formula only, not end-to-end engine behavior or SQL Server parity.

### Generated arithmetic comparison over TDS

ArithmeticCampaign crosses the six domains above with five operators,
typed NULLs and non-null operands, then compares direct, derived and CTE
queries through SqlClient (1,080 executions per engine). Local consistency
alone missed 540 differing observations against Azure SQL Edge. Correcting
decimal arithmetic nullability left 15 differences. Arithmetic overflow must
retain state 2 through the storage boundary, distinct from CAST conversion.
Remainder requires both operands to fit 38 digits after scale alignment,
even when i128 can hold the 39th digit. Four operand pairs failed this
constraint on Edge in every query form. The local gate now requires the
complete error triple for these cases and the addition overflow.

Run the filtered test with the typed oracle settings for real servers.
POCKET_ARITHMETIC_EDGE=1 is exploratory only and incompatible with the
required reference gate. Extend the campaign to seeded nested expressions,
mixed types, parameterization and reduced counterexamples. Check non-default
session settings and precision limits for unequal-scale addition separately.

### Nested arithmetic generation and reduction

NestedArithmeticCampaign uses seeds 1729, 65537 and 314159. Each generates
100 expressions by default. Set POCKET_ARITHMETIC_CASES=1000 for the longer
run. Compare direct and CTE results on each connection and across engines.
Group failures by differing fields or error triples and greedily replace
subtrees while preserving that signature. A group can contain unrelated
causes. Seed and index reproduce the original expression.

SQL Edge exposed 44 value differences in the first 300 expressions. All
three reduced examples were divisions. Exact division and decimal AVG
discard the remainder, while explicit narrowing casts still round. Direct
Edge replay of the two corpus queries and separate cast controls confirmed
the distinction. All 300 passed after separating those operations. The
3,000-expression run exposed a separate alignment overflow (65537/529).
Validate both rules with 2022 and 2025 before generalizing to all profiles.

### Bound addition across unequal scales

The binder derives the common domain. The catalog passes that domain to
SqlDecimal for both addition and subtraction. Instead of multiplying the
coarser operand to the finest scale and overflowing before the sum, split
the fine operand into whole output units and a signed residual. Resolve
half ties using the combined sign. SQL Edge confirmed the tie directions
for ±1 plus ∓0.5 at scale zero. The minimized 65537/529 case now returns
-20.890 at scale 23. All 3,000 direct and CTE pairs matched Edge after
this change. Stored two-argument UDFs, mixed approximate operands and
prepared statement reuse still require dedicated differential coverage.

### Mixed numeric precedence and failed RPC preparation

MixedArithmetic compares decimal(18,4) against four integer types, REAL and
FLOAT in both operand orders with five operators, three parameter sets and
two preparation modes. SQL Edge matched all 240 integer cases. All 120
approximate cases initially differed because the binder selected decimal
before approximate precedence. The approximate operator now converts both
operands and the result at the chosen width. Modulo is rejected at binding.
The UDF reads session settings and must not be marked deterministic.

After correcting precedence, eight reuses of failed prepared commands still
differed. Edge emits the primary error and 8180, then SqlClient attempts
handle -1 and receives 8179. Preserve the error sequence and invalid output
handle across inline, worker and reset RPC paths. All 360 comparisons now
match Edge. The preparation classification is partial. Verify additional
syntax, deferred compilation and execution failures on SQL Server. Check
subnormal values, non-default settings and float overflow separately.

### Correlation scope and preparation diagnostics

Keep lexical widths alongside the nearest-first correlation columns. Resolve
qualifiers at the nearest visible level before looking up a column, and reject
ambiguous unqualified matches at that level. Previously a three-level
correlation with an inner alias d missing k returned the outer d.k value
(3 after adding the parameter), where SQL Edge raised 207. Avoid appending
the inherited suffix repeatedly when descending. Security predicates use the
same scoped descent and restore the active-object stack on failure.

Eight SqlClient preparation sequences compared against Edge, including
ambiguous outer columns (209) and missing qualifiers (4104). Edge temporary
table controls distinguished UNION ORDER BY with the invisible second
qualifier (4104) from a missing column on the visible first qualifier (207).
Both wave tests now require both diagnostics. Extend the same checks to
APPLY, XML projections, recursive CTEs and multi-part diagnostic text.

### Lateral visibility and JOIN predicates

Pass enclosing columns once from the query to table expressions. APPLY
adds left siblings to this scope, including generic rowsets (OPENJSON).
Ordinary JOIN excludes left siblings from its right table expression.
ON sees both operands plus enclosing levels. VALUES and multi-statement
TVF lowering consume the supplied scope without duplicating ancestors.

ApplyScopeMatrix compares 384 singleton APPLY/scalar pairs and six JOIN,
VALUES and OPENJSON controls over SqlClient. Distinct sentinel values
also test lexical resolution locally. An extra outer alias made 16
unambiguous lookups incorrectly return 209. A correlated ON incorrectly
raised 4104 and illegal lateral CROSS JOIN reached storage (50000).
All 774 executions matched SQL Edge after correction. Real SQL Server,
multirow lateral cardinality, XML and TVF-specific cases remain pending.

### Per-parent row limits

Use the ranked projection for nonliteral TOP in a correlated query. SQLite
LIMIT cannot see an enclosing row. Keep ordinary constant limits on the
direct path. Reject references back to the query defining TOP (4115), even
through a nested scalar SELECT. ApplyMultiplicity compares exact metadata
and ordered rows from APPLY against Edge and an independent windowed join
over seeds 239, 617 and 1907. It covers duplicates, NULLs, absent children,
DISTINCT, ties, zero limits, per-parent limits and both sort directions.
288 pairs passed on Edge. Extend to correlated OFFSET/FETCH and verify
limit evaluation on empty input and all advertised SQL Server releases.

### Correlated pagination

TOP, OFFSET and FETCH share lexical validation for local column references.
For correlated query specifications, rank after DISTINCT and filter using
row number minus offset to avoid overflowing offset + fetch. Ordinary
uncorrelated pages retain direct LIMIT/OFFSET. The extended campaign matched
312 ordered query pairs and nine invalid-expression forms across three seeds
on SQL Edge. This includes 24 per-parent page pairs. Correlated set-operation
pagination, volatile bounds, empty-input validation and grouped pages need
further investigation. SQL Server 2022/2025 checks remain outstanding.

### Compound query pagination belongs to a grammar context

SQL Edge distinguished a statement-level UNION ALL ordered by the first
output name from a derived query ordered by the last operand's name.
OFFSET 1 over two singleton branches retained the second row at statement
level and the first row inside the derived table. A separate SELECT around
the complete set restored whole-result pagination. The parser now attaches
nested ordering and pagination to the operand before combining branches.
No statement-text inspection is involved.

SetPagination compares 96 APPLY and independent ROW_NUMBER pairs across
four operators, order by name, ordinal or qualifier, both directions, both
APPLY variants and optional FETCH. Eight additional controls cover branch
ownership, CTEs, scalar subqueries and errors. These matched SQL Edge.
Check SQL Server 2022 and 2025, explicit parenthesized operands, INSERT
sources, view definitions and FOR XML/JSON ordering independently.

### Stored compound queries and writes

Views and inline table-valued function bodies use the subquery grammar,
including WITH prefixes. INSERT SELECT retains statement-level ordering.
StoredSetCampaign compares four set operators through direct INSERT, view
and function reads and writes. Each write checks row count, ordered target
contents and rollback. Transactional ALTER VIEW checks repeated query
text before ALTER, after ALTER and after rollback. All matched SQL Edge.
Reference objects have unique names in tempdb. Check invalid module
replacement, prepared client handles, schema refresh and real releases.

### Inline function definition integrity

Inline TVFs previously skipped body binding at CREATE and ALTER. A broken
replacement could report success and overwrite a usable definition.
Bind the query before catalog writes or DDL triggers using the declared
parameter types and no caller scalar variables. Validate projection names
using the stored relation rules, with 4514 for unnamed function columns.
InvalidModuleReplacement checks 207, 4514, 4506, 137 and 208 against
SQL Edge and re-reads the original function after each failed replacement.
Check table-valued parameters, recursive definitions, cross-database
dependencies and independent SQL Server profiles separately.

### Statement transaction state

XACT_STATE() is volatile. With no explicit transaction SQL Edge returned
0 on a standalone SELECT, but 1 when the statement accessed a table,
including reads with @@TRANCOUNT = 0 and INSERT/UPDATE expressions.
The ledger workload reproduced this distinction after COMMIT. Track storage
access in the binder and resolve deferred state slots across set operands
without reusing literal slots. Explicit and doomed transaction states take
precedence. Existing transfer and contention tests now check the standalone
zero state separately from the active read. All 24 generated transfer
schedules matched Edge. Verify optimizer-elided reads, system tables,
SELECT INTO, cached execution and both SQL Server releases.

### Named rollback boundaries

The AST distinguishes a quoted identifier starting with @ from a variable.
Reject literal transaction names over 32 UTF-16 units during parsing, before
prior writes in the batch can execute. Variable names retain whitespace
and are length-limited at execution. NULL rollback means full rollback,
empty text raises 6401 state 2, and non-string types raise 3914.

Compare outer transaction names exactly. For savepoints, use the same
default collation key in deferred operations and materialized SQLite
savepoints. Resolve the most recent matching savepoint before considering
the outer name. SQL Edge and SqlClient matched 20 schedules at READ
COMMITTED and SERIALIZABLE, plus the variable-domain and batch-atomicity
controls. Audit non-default server collations, supplementary Unicode at
the width boundary, null SAVE semantics and archive replay separately.
Changing transaction AST fields from String to TransactionName affects
downstream users that construct parser nodes directly.

### Driver transaction boundaries

Decode the complete [MS-TDS transaction manager request](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tds/0fb28ba5-ddcb-4d02-95c3-aa5b05ec6092)
before invoking session operations. An incomplete savepoint name previously
became an unnamed full rollback. Exercise every proper prefix of 72 generated
requests and verify on the wire that rejected messages preserve the savepoint.
Use the session transaction ID for the matching begin and end tokens.
Archive driver isolation and quoted names together, including inherited
isolation. Replay tests compare committed rows and the session isolation DMV.

SqlClient named transactions were checked against SQL Edge at four isolation
levels. This checks session settings and rollback effects only. Lock behavior,
snapshot conflicts, descriptor validation on incoming requests, error numbers
for malformed packets and SQL Server 2022/2025 remain unverified. DTC address
discovery still returns an empty acknowledgement. Distributed enlistment is
unsupported.

### Transaction notifications and EXEC scope

Observe outer transaction transitions at the session lifecycle boundary.
Per-request observation is optional. A change in depth alone cannot model
commit followed by begin within one batch. Streamed and buffered TDS responses
share the notification cursor and DONE transaction flag. Nested BEGIN, inner
COMMIT and savepoint rollback do not retire the outer descriptor.

Check EXEC depth after successful module or dynamic SQL execution. SQL Edge
reported 266 (severity 16, state 2) for explicit depth changes with implicit
transactions off. The changed transaction state and prior result sets survive
that diagnostic. SqlClient comparisons cover SQL and parameterized completion
of driver transactions, prior rows read before NextResult raises 266, dynamic
BEGIN, and implicit DML. Verify nested result ordering, cancellation races,
bulk requests and prepared statement diagnostics against 2022 and 2025.

### Implicit transaction entry

With IMPLICIT_TRANSACTIONS enabled, an SQL BEGIN at depth zero starts
an unnamed outer transaction before the explicit BEGIN. A SqlClient
transaction manager BEGIN enters at depth one. The distinction affects
named rollback, nested commit and the replay boundary.

Inspect the query tree for table access before selecting an execution
path. Scope CTE names, descend into expressions and assignments, and
distinguish constant rowsets from table reads. SqlClient checked 14 query
shapes against SQL Edge, plus explicit and driver nesting. Coverage does
not establish parity for catalog-dependent functions, views, sequence
access, failed name resolution or all implicit-transaction DDL.

ImplicitReadComposition pairs a constant and a table scalar subquery
across 13 expressions and four assignment/projection contexts. SQL Edge
exposed 28 cases with the right integer and wrong transaction depth.
All 104 now match for that pair of observables. Structural analysis prunes
only proven constant branches, with integer comparisons restricted to
representable int literals. Broader constant folding, conversions, UDF
bodies and collation-dependent branches still need differential coverage.

### Savepoint ownership in an uncommittable transaction

Keep the ordered names in the session and use opaque numeric slots in
deferred operations and SQLite. Resolve the name before deciding whether
rollback is legal. A missing mark gives 6401 and a present mark gives
3931. An exact outer transaction name permits full rollback unless a mark
shadows it. SQL Edge matched seven post-failure operations including error
state, depth, XACT_STATE, visible sum and post-rollback row count. The
embedded controls exercise deferred and materialized storage separately.

### XACT_ABORT diagnostics

Carry the origin on SqlError, replacing a mutable last-statement flag.
External Rust callers constructing SqlError literals now need the origin
field or SqlError::new. THROW, including rethrow, honors XACT_ABORT even
with error 50000. Check transaction effects at statement failure and
report 3998 after prior results if a caught error leaves a doomed transaction
at the request boundary. Eight SQL batch and RPC schedules matched Edge
for caught and uncaught THROW, with XACT_ABORT on and off.

Live SQL Server 2022 and 2025 confirmed the distinction between a
RAISERROR caught in TRY/CATCH (XACT_STATE -1) and a direct RAISERROR
(XACT_STATE 1) with XACT_ABORT ON. With no explicit rollback in CATCH,
a doomed transaction produces 3998 at batch end. Test the retained reset
path separately by injecting the doomed state before reset. The crash
test uses Cargo's selected binary so custom target directories cannot
silently test another checkout or a stale build.

### Durable writes preceding a terminal error

A failed request used to disappear from the transaction journal even when
its earlier INSERT remained committable. The two-row leader reproduced as
one row on the follower. Track top-level execution progress for batches
and RPC. On terminal failure use parser boundaries, reparse the completed
prefix and check its AST before journaling. Keep parameter declarations
and batch scope. No parser pass is added on successful requests.

For a local autocommit batch ending in THROW, separate approval of the
completed writes from delivery of the SQL error. Failed replication votes
must leave neither rows nor archive entries. The controls cover ordinary
and parameterized execution in both autocommit and explicit transactions,
plus rejection with an independent reader. Partial compound writes in an
open journaled transaction can require full rollback with an internal
error. Mixed commit boundaries, prior nonfatal errors, control flow,
and effects of a failed statement itself still require separate coverage.

### First live typed baseline

SQL Server 2022 16.0.4335.5 and SQL Server 2025 17.0.5075.4 ran in
isolated local Developer containers. Both returned 35 passing and 19
failing TypedOracleTests out of 54 each at 705f5c2. Failure groups were
DocumentDiagnostics, ComputedDecimalOrder, JsonPathCampaign, ExtremaCampaign,
ProjectionCampaign, MixedTemporalKeys, NestedScopeCampaign, ExtremaDecimalScale
and OrderedWorkloads. Each generated test may stop at the first difference.
Do not count unvisited cases as successes. The expanded DoomedTransactions
test passed on both versions after correcting the caught RAISERROR rule.

### Numeric precision and projection metadata on 16.0 and 17.0

Both reference servers report decimal(38,1) for extrema over decimal(38,1)
and decimal(38,2), including the three-operand case with decimal(38,3).
The result over money and decimal(20,1) is decimal(23,4). Use branch
widening without a second scale override. Both live typed runs improved
from 35 to 42 of 54 after this and the conversion, count, ranking and
extrema nullability corrections. Remaining failures include metadata,
relation diagnostics, temporal comparisons and ordered result streams.

### Live projection and JSON follow-up

The same 2022 and 2025 servers each passed 52 of 54 TypedOracleTests.
Resolve explicit view column lists using relation alias rules. Both
servers report severity 16 for duplicate row sources and projection
errors. OPENJSON exposes a non-null nvarchar(4000) key and tinyint type.
The JSON grammar reports different path error states on 16.x and 17.x.
Arithmetic metadata can be nullable even with non-null inputs.

Open groups are MixedTemporalKeys and OrderedWorkloads. The latter
includes metadata discrepancies in XACT_STATE and decimal projections,
plus a result stream alignment difference at an overflow. A failed group
can contain multiple defects. These counts apply only to the typed suite,
not all T-SQL or all client drivers.

### CI fidelity and projection contracts

SQL Server 2022 and 2025 describe CASE and IIF using result branch
nullability, with an implicit NULL for a missing ELSE. XACT_STATE is
nullable in result metadata. ABS preserves decimal precision and scale.
MixedTemporalKeys now passes. OrderedWorkloads still differs starting at
the missing result metadata before a caught overflow. Treat state and row
differences as CI risks even when client code reports success.

Both live engines inserted 3, 3 and 2 rows with SET ROWCOUNT 2 and
successive INSERT TOP(3), TOP(75) PERCENT and unrestricted four-row
VALUES sources. Explicit TOP owns the limit for that statement only.
Apply this in ordinary inserts and trigger transition row selection.
OrderedWorkloads now agrees on [10,3,126] for INSERT SELECT on both
versions. Overflow event order and identity behavior remain open.

### Outer identity scope

SQL Server 2022 and 2025 retain SCOPE_IDENTITY across ad hoc requests
on one connection. After inserting 7, a separate batch read (7,7),
nested EXEC read (NULL,7) and inserted 8, then the next batch read (7,8).
Preserve outer identity until connection reset and isolate nested execution.
The prior trigger test incorrectly expected a NULL outer identity.

### Failed projections

Live SqlClient checks against SQL Server 2022 and 2025 confirm that a
caught SELECT can publish metadata and complete rows before CATCH, even
when the first step fails. Preserve that prefix at the user-facing SELECT
boundary. Consumers of intermediate rowsets still propagate the error
without exposing raw transformation inputs. Test zero and one prior row,
division by zero and a failed conversion. Check compiled streaming separately.

Compiled TDS reads now retain the reset prefix, metadata and completed
rows on failure. Explicit row completion distinguishes a failed decode
mid-row from a failure while fetching the next row. OrderedWorkloads
now agrees at the uncaught integer overflow and the caught ABS overflow
on both live versions. The campaign still has 65 differing event positions
per version, including MERGE metadata, RPC diagnostics and explicit
identity with OUTPUT INTO. Event counts are not independent defect counts.

### Decimal data length

Both references returned 5 bytes for zero across 76 precision and scale
pairs. Stored values, variables and aggregate results use a sign byte
plus occupied 32-bit words of the absolute unscaled value, minimum one.
Keep maximum storage and wire precision separate. Use the same exact
decimal operation from planner evaluation and SQLite lowering. The signed
boundary campaign around 2^32, 2^64 and 2^96 at three scales now matches
both references, reducing OrderedWorkloads mismatches from 65 to 23.

### RPC rejection precedence

Both references reject excess RPC arguments with 8144 state 2 even when
an invalid name occurs first. At matching arity a duplicate or unknown
name leaving a mandatory slot open instead reports 201 state 4 for a
procedure and 8178 state 1 for sp_executesql. Test both name positions,
cold and warm binding, absence of writes and valid retries. These results
cover ordinary scalar declarations. Optional, alias and TVP interactions
need additional differential checks.

### Diagnostic ordering after a partial SELECT

SqlClient must observe ERROR before DONE for uncaught projection errors.
An early DONE made ReadAsync return false in three seeded arithmetic
campaigns and one deterministic group. Distinguish projection errors
from independent errors in a subsequent statement. Both buffered and
streamed writers now use the same rule. Recursive CTE output metadata
is nullable regardless of the anchor on both live versions. The final
typed run passed 56 of 57 groups per version. OrderedWorkloads still
differed at 18 positions, including ordering, identity and diagnostics.

### Identity publication in INSERT

SQL Server 2022 and 2025 agree across twelve ad hoc requests. An INSERT
into a table without identity clears both session counters, including
when no rows match. An empty insert into an identity table retains them.
When both source and OUTPUT INTO target have identity, publish the last
destination identity and preserve the actual source key in the row.
UPDATE OUTPUT INTO does not publish the destination identity. Distinguish
native rowids from catalog-managed ranges in the bound assignment.
Further checks remain for bulk loads, triggers, RPC scope and failed writes.

### MERGE images and row assignment errors

Use possible MERGE actions to determine whether inserted, deleted or
source images can be absent. Compare unordered rows with duplicates,
schema and ordered post-write state across six action combinations.
Both live servers report 213 state 7 for narrow and wide INSERT EXEC
results. Keep procedure assignment separate from bulk and OUTPUT INTO.
The typed run passed 58 of 59 groups on 2022 and 2025. Ten differing
positions remain in OrderedWorkloads, in ALTER conversions, ordering
and collation diagnostics. This is not a general compatibility rate.

Both servers report 468 severity 16 state 9 for conflicting comparison
collations. Expanded the existing write checks with equality, inequality,
ordering, LIKE, IN and BETWEEN. The targeted rerun leaves eight positions
in OrderedWorkloads, five ALTER diagnostic chains and three ordering cases.

### Conversion failures and statement termination

The binder now receives database and compatibility context for column
rewrites. DML and DDL share truncation diagnostics. SQL Server 2022 and
2025 return 8114 state 5 for invalid NVARCHAR to BIGINT, DECIMAL and
FLOAT during ALTER, and 245 state 1 for INT, SMALLINT and TINYINT.
Compiled and coordinated write failures must retain their DML origin so
the wire encoder can report statement termination. The five previously
different error chains now match. Three ORDER BY differences remain.

### Unicode word order

Use a distinct SQLite comparator and matching planner key for default
Unicode comparisons. Do not change the ordering of existing ANSI indexes.
Range and sort queries may need an extra sort over old keys. Equality
retains the declared index collation. Tests cover indexed and unindexed
sorting, ranges, window order, ordinals, MIN/MAX and binary overrides.
Non-ASCII linguistic weights and other locale profiles remain incomplete.
On this machine 999,900 optimized-build comparisons of adjacent generated
SKU keys took 10–11 ms with the alphanumeric branch versus 113–115 ms with
the general iterator and 7–10 ms with the old byte comparator. This does
not measure indexed query throughput.

The typed suite passed 60/60 on 2022 and 2025 before adding NullTransport.
The separate numeric sqlcmd run passed 28/30 on each. Its two differences
involve rendering SQL NULL as truncated text or 0xNULL. SqlClient verified
the cell values but found additional column name and NULLIF metadata gaps.

### Typed keys in secondary filegroups

Directory startup previously skipped qualified physical names. Legacy TEXT
indexes could therefore admit equal sql_variant keys encoded as INT and BIGINT.
Attach catalogued storage before the migration transaction. Rebuild each
table, its indexes, triggers and nullable key guards in its original schema,
preserve any identity high-water mark and check foreign keys per changed schema.
A missing file blocks reopening instead of creating empty replacement storage.

Local coverage includes a conflict in the second file, rollback of the first
file, repair and two reopens, trigger side effects and missing storage. This
establishes rollback on ordinary errors only. Crash recovery across distinct
WAL files, concurrent external file replacement, encrypted column keys and
filegroup-specific SQL Server diagnostics remain unverified.

SQLite omits the attached schema in column-based constraint errors. Resolve
the local physical name only when it identifies a single catalog object.
A directory fixture now distinguishes an explicit unique index (2601/14/1)
from a primary key (2627/14/1) on the same secondary filegroup table. SQL
Server 2022 and 2025 returned these triples on equivalent temporary tables.
The reference probe did not provision secondary files.

### Nullable duplicate key diagnostics

Resolve a nullable guard through its owning object and enabled logical key.
Use the same diagnostic formatter as ordinary unique keys. The live named
error corpus compares number, severity, state and message for nullable
composite constraints and filtered indexes on SQL Server 2022 and 2025.
A legacy guard with an unknown object ID or a temporary guard retains the
error class but lacks catalog-backed detail.

Open work: capture the actual conflicting row and converted key values at
execution time. Bound SQL hints cannot reliably describe computed values,
multi-row writes, partial updates or overlapping filtered indexes. Avoid
reporting the first VALUES tuple for a later conflict or interpreting length
check metadata as user input. Cover these paths with typed client tests.

### Observe the failing write candidate

For local catalog tables, complex INSERT sources and updates to unique keys
now observe converted NEW key columns with a connection-local BEFORE trigger
inside the statement boundary. The runtime retains the latest candidate
through SQLite ABORT. It restores prior state on return. Capture is limited
to 126 projected columns and excludes masked and encrypted columns.
Single-row VALUES, temporary and cross-database targets and fast RPC writes
still need coverage beyond the existing hints. Filter changes without a key
assignment and generated keys remain open. SQL Server 2022 and 2025 matched
the four named error scenarios, including a second-row VALUES collision,
INSERT SELECT, computed UPDATE, XACT_STATE and aggregate postconditions.

### Identity consumption on uniqueness errors

Count attempted rows, including the failing row, at the same candidate
boundary. For eligible implicit identities hold the writer until the failed
DML rolls back and its consumed prefix is retained. Reuse IdentityRange for
custom increments, including decreasing sequences. A first failed batch can
create a counter even when the table is still empty. SQL Server 2022 and
2025 both passed six named error scenarios, including first-row, second-row,
negative increment, explicit rollback and first-ever batch collisions.

Remaining probes include OUTPUT INTO, EXEC sources, user triggers, temporary
tables, MERGE, cross-database writes and competing writers. Do not infer an
allocation count from the number of input rows. In the initial in-memory
release sample, median microseconds for 1/2/64/512-row VALUES on a two-column
unique key were 65/55/197/1197 before capture and 55/84/222/1236 after capture.
The setup cost on short batches needs investigation. These are single-machine
measurements, not client throughput or a comparison against SQL Server.

Two concurrent directory writers each alternated 20 failed batches and 20
successful inserts. Seven runs retained 42 rows and reached ID 122 after
restart and a final insert. This checks contention in one process. It does
not exercise a process crash between the conflict and counter persistence.
A prototype retaining the TEMP trigger reduced the short batch sample to
61 microseconds but risks stale column references across DDL and affects
unrelated writes on the same connection. Keep statement-local lifetime.

Filtered index membership updates now observe NEW keys even when assignments
only change predicate columns. Both NULL and non-NULL conflicts, diagnostics
and final row state passed in the seven named scenarios on 2022 and 2025.
Computed keys conservatively take the same path and need separate probes.
Skip candidate setup for implicit native AUTOINCREMENT when the catalog
proves there is no other enabled unique key and no user trigger. This
does not remove setup cost for short batches with secondary unique keys.

### Ordered INSERT and OUTPUT INTO

SQLite RETURNING buffers the entire write. That let a source collision on
row three hide a destination collision on row two. Bind the typed relation
once and interleave its physical writes and OUTPUT assignments. Track both
candidates independently, roll back both tables before retaining their
respective identity prefixes, and keep the writer throughout. The direct
local table path matched both live servers for simultaneous conflicts and
a self-reading SELECT with two custom identities. Trigger projections,
synonyms, temporary tables and statement failures other than uniqueness
still require separate allocation checks.

Input snapshots also cover scalar subqueries inside VALUES. Without this
boundary a second COUNT over the target saw the first row of the same
INSERT. Materialize relation-reading inputs before any assignment using
the binder's nested SELECT signal. Both references passed all ten named
scenarios. SqlClient additionally compared parameterized competing errors,
transaction state, affected rows and the two tables after a rollback.

### Streaming destination reuse and shared identities

A destination RowWriter prepares once per statement and acquires a custom
range only for nonempty input. If both writes allocate from one table's
custom counter, use alternating offsets and count both in one observer.
The binder freezes relation reads before allocating source identities.
Both real servers passed 11 named cases and 72 SqlClient groups including
decreasing shared identity, competing errors and rollback. For 256 rows
in an in-memory debug build (31 iterations), ordinary destination median
went from 3.28 ms to 2.28 ms and custom identity from 9.27 ms to 3.09 ms
compared with preparing the destination once per row. This does not measure
release throughput. Separate coverage is pending for mixed explicit and
automatic identities on the same object and for rowversion projections.

### RPC admission for candidate-dependent errors

Compiled multi-row INSERT and key-affecting UPDATE previously returned
2627 and 3621 without the duplicate key value. The compiled plan admission
check now shares candidate selection with the dispatcher and falls back
before execution when the write needs observation. Reusing one SqlCommand
with different inputs now matches all messages, error triples and persisted
count on both versions. All 73 SqlClient groups and seven performance tests
passed. Single-row RPC key text, cached plans under concurrent schema
changes and the cost of falling back for successful key updates need probes.

### Single-row conflict diagnostics and queued completion

A reused SqlCommand inserting (n,k) into a UNIQUE(k,n) table lost the
conflicting tuple even though the write failed with 2627. A detached
group-commit session could also panic during catalog lookup. The engine
now owns completion, reacquires the connection on SQLite failure and
uses the failed request's parameters. A plan stores only a read-only
projection of primitive inputs with assignment conversions. Computed
inputs such as @v+1 need the actual candidate row, so keyed writes
requiring observation go through the dispatcher. This avoids rerunning
user expressions and replaces parsing of lowered SQL for key hints.

Both primitive and computed variants failed before their respective
changes on SQL Server 2022 and 2025 comparisons. All 73 SqlClient groups
passed on both after the changes, including exact SqlError sequences and
row counts. Detached group commit has a local regression test. Omitted
key columns supplied by defaults, masked keys, concurrent schema changes,
and throughput on computed inserts require separate verification.

### Omitted composite key inputs

A primitive VALUES row alone does not prove that every key component
is supplied. With UNIQUE(n,k,d), inserting only k omitted both an implicit
NULL and a DEFAULT 17 from diagnostics on SQL batches and RPCs. Both
compiled admission and the dispatcher now check the omitted columns
against enabled unique keys. Capture the actual candidate when needed
without evaluating defaults again. The live 2022 and 2025 probe compares
both SqlError sequences and the ordered rows left after both failures.
Generated identity collisions, protected columns and temporal period
keys still require independent probes.

### Reused commands across transactional schema changes

CachedInsertAcrossIndexChanges reuses parameterized SELECT * and INSERT
commands while another connection adds, populates and drops a BIGINT
column and creates and drops a composite unique index. Within a transaction
it drops the index, inserts a duplicate, adds a column and rolls back to a
savepoint before retrying the insert and committing a different key. The
2022 and 2025 comparisons passed for typed values, column schema, row counts,
error sequences and persisted rows. This schedule orders the DDL between
commands. It does not test a DDL commit racing an in-flight statement.

### Schema modification contention before binding

While another session held an uncommitted DROP INDEX, SQL Server 2022
and 2025 returned error 1222, severity 16, state 56 for SELECT and DML.
PocketTSQL leaked a SQLite schema error as 50000 on reads and used the
data lock state 51 on writes. The lock manager now tracks table names
before catalog lookup for ALTER TABLE, DROP TABLE and named index DDL.
Direct readers and DML targets wait before binding. Schema ownership
survives repeated changes, follows savepoint depth, and on commit is
released after catalog version publication. The local lock test checks
that rollback does not discard earlier schema or row locks.

The two-connection SqlClient schedule passed on both versions with
LOCK_TIMEOUT 0 and 100, including NOLOCK, retry after rollback and typed
result metadata. This is partial coverage. A pre-bind probe does not hold
a stability lock for an entire running statement. Nested sources, views,
aliases, cross-database operations, unrelated tables under SQLite shared
cache, cancellation during a wait and the reverse race (DDL starting
during an active read) still require investigation.

### Nested relation discovery

CTEs, derived tables, set operations and scalar, EXISTS and IN subqueries
escaped the direct-target schema probe. The parser now enumerates relation
references, tracking CTE scopes and DML aliases and walking nested expressions,
joins, windows, DML sources and OUTPUT destinations. The schema probe,
disabled clustered index checks and compiled SELECT admission use this
traversal. Unknown table or policy metadata disqualifies a compiled SELECT.

The two-session schedule failed on both reference comparisons before the
change. All 76 SqlClient groups passed on 2022 and 2025 with six nested
reads and three writes sourcing a locked table at 0 and 100 ms. This
checks schema contention only. Alias resolution under case-sensitive
collations, unused CTEs, view and synonym expansion and the lifetime
of locks during streaming remain open.

### DDL against retained data locks

Before this change, dropping an index succeeded while another transaction
held a HOLDLOCK read on the indexed table. Both SQL Server versions
reported 1222/16/56. Name-only schema coordination failed to see the
existing object and row locks. Under the lock manager mutex, schema
requests now check the resolved object ID and database against held data
locks. While DDL owns the name, an object mapping lets later row and table
requests detect the conflict as well. Cleanup follows lock ownership.

The 78 SqlClient groups on each reference include filtered and unfiltered
HOLDLOCK reads, ALTER TABLE and DROP INDEX, timeout 0 and 100, rollback
and a successful DDL retry. This covers retained transaction locks, not
a read with no retained lock. The latter needs an execution lifetime guard
and a deterministic in-flight comparison, including cancellation and sink
abort. Object replacement between lookup and grant remains a race to test.

### Stability for compiled read execution

A second session attempted ALTER TABLE at the first delivered row. With
LOCK_TIMEOUT 0 both reference servers returned 1222/16/56 and permitted
the change after cancellation. The compiled engine initially leaked
50000 from sqlite_master. The reference probe uses a backpressured
SqlDataReader. The local probe pauses in CompiledRowSink and checks
normal completion and early abort. These probes do not establish TDS
cancellation parity.

A plan retains gates for its distinct table names. Readers acquire them
before executing and recheck lock ownership and catalog generation.
Schema changes publish ownership before draining active readers and
reuse the remaining timeout budget. Gate lifetime includes parallel
execution and delivery to the sink. The registry retains weak references.
Buffered execution, the bind phase, concurrent object replacement and
cancellation while waiting for a gate are not verified by this probe.

The same debug profile before and after the streaming guard, four runs
per build in alternating ABBA order, gave median point-read rates of
509,993 to 479,345 RPC QPS (one thread), 363,683 to 347,866 ad hoc QPS
(one thread), and 2,452,120 to 2,275,826 RPC QPS (eight threads).
The SQLite snapshot control also fell from 4,222,133 to 4,046,402 QPS.
These are local diagnostic measurements, not release estimates. Measure
optimized builds, reduce shared reader contention, and verify memory and
latency for multi-table plans. The single-table allocation suite passed.

### Compiled reader contention

The first gate design shared a reader counter across sessions. Each local
cached statement now registers one gate for all its sources. Schema change
takes a snapshot of live gates after claiming the name, then drains each
under one timeout budget. Ordinary hits only touch their own gate, including
joins. The registry keeps weak references and prunes expired entries on
growth. The lock test covers a join and a separate reader of one input.

Release point-read medians (QPS), six interleaved runs per distinct binary
after workspace tests finished, using raw_sqlite_vs_pockettsql_engine_qps.
An initial comparison using identical cached binaries was discarded.

| Build | RPC 1 thread | Ad hoc 1 thread | RPC 8 threads | SQLite snapshot 8 threads |
| --- | ---: | ---: | ---: | ---: |
| 521973d before streaming guard | 1,744,515 | 1,509,835 | 9,059,209 | 13,837,193 |
| d395bfc shared gate | 1,693,617 | 1,479,490 | 4,861,623 | 13,370,153 |
| Session-local gate | 1,706,618 | 1,487,486 | 8,706,663 | 13,242,070 |

The remaining 2.2% single-thread and 3.9% eight-thread RPC gaps include
machine variability. The snapshot control also moved by 4.3%. Measure
tail latency and cache churn under schema changes separately. This is an
embedded engine benchmark, not a comparison to SQL Server.

### Attention while a write waits for a lock

An UPDATE waiting behind HOLDLOCK committed after SqlClient cancellation
when the owner rolled back. A subsequent increment observed 111 instead
of 11. Both SQL Server versions acknowledged cancellation before unlock.
A schema wait delayed acknowledgement too. SQLite interrupt alone does
not reach condition variables. Requests facing existing locks avoid
inline execution, and logical and reader-drain waits now poll the same
request cancellation flag at most 10 ms apart while blocked. Cancellation
is checked before granting a lock and again before writing. Failed drains
release provisional ownership. Worker startup no longer clears a pending
attention. The wire response preserves the engine's cancellation diagnostic
and sends 3621 for the observed DML wait with XACT_ABORT off. Attention
bypasses TRY/CATCH.

All 16 SqlClient combinations passed against both 2022 and 2025 (batch
or RPC, row or schema wait, explicit or implicit statement transaction,
XACT_ABORT on or off). They compare error sequences, acknowledgement
before owner rollback, transaction state and a subsequent committed write.
Local tests cover cancellation during reader drain and indefinite waits.
Pending areas include inline admission races, bulk copy, queued commit,
cancellation after SQLite begins writing and disconnect cleanup.

An attention that arrives before the write reaches the lock ends it without
3621. The test therefore reads `sys.dm_exec_requests` on both servers and
cancels only when the write waits.

### Request-scoped attention and durable outcomes

Clearing attention on worker entry lost pending requests. Removing that
reset alone left the embedded session cancelled on its next call. The
outer request now consumes the signal after execution, including early
compiled rejection. A local test arms attention before dispatch and
reuses the same primary key in the next request.

The expanded live matrix adds TRY/CATCH to the four axes above. Both
servers matched all 32 scenarios, including the value in the surviving
transaction before cleanup. The test commits any remaining transaction,
then checks the result after a new write. This avoids hiding a cancelled
write behind a test rollback. The wait scenario uses a 150 ms delay and
requires that the request is still pending at cancellation. Local lock
tests synchronize on the actual wait graph or schema ownership.

### Discard incomplete TDS requests before dispatch

The first header carries reset options, while the last carries IGNORE.
Preserving only the first header or dispatching a single ignored packet
could execute an abandoned INSERT. Assemble the flags before dispatch
and consume pending bulk state on discard. SQL Server 2022 and 2025
returned DONE_ERROR with CurCmd 0 for SQL and RPC and 0xFD for bulk.
The raw probe compares bytes and subsequent rows for single and split
SQL batches, RPC and armed bulk. SqlClient abort tests separately check
transaction state, commit and contents across four batch configurations.
MARS shares the handling but still needs independent live coverage.

### Admission and cancellation of bulk writes

A complete bulk request bypassed the DML lock manager. With a concurrent
HOLDLOCK scan, SqlBulkCopy inserted a second row while SQL Server 2022
and 2025 timed out and retained only the first. Bulk now uses INSERT's
table lock and snapshot key before acquiring the storage writer. The
statement lock guard releases on error in autocommit. Explicit transactions
retain their locks. This still uses conservative table keys, so disjoint
range concurrency and lock escalation need independent verification.

An embedded test injects cancellation before admission and after the
first or last actual write, with and without an outer transaction.
The write scope checks cancellation before commit or savepoint release.
The six local cases verify atomicity and request cleanup, not live timing
equivalence. The live blocked bulk comparison checks SqlClient diagnostics
(including termination INFO without an extra severity-11 error), progress,
connection state and durable rows. Outstanding cases include XACT_ABORT,
explicit transaction timeouts, snapshot races and MARS attention.

### Bulk transaction completion

The blocked SqlBulkCopy matrix now crosses external transaction ownership
with XACT_ABORT ON and OFF. On SQL Server 2022 and 2025, ON rolls back
an earlier marker write in the same transaction and invalidates the
SqlTransaction. OFF leaves it committable. Previously both committed.
Use the same uncaught statement rollback policy in bulk and batch and
retain typed bulk outcomes through attention handling so transaction
notifications reach SqlClient. MARS cancellation remains unverified.

### Bulk key diagnostics

Compare a successful prefix followed by a conflicting key under both
XACT_ABORT settings. The SQL Server 2022 and 2025 probes check the
entire SqlException collection, transaction state and two tables after
commit. Both return the conflicting key in 2627 and only append 3621
with XACT_ABORT OFF. A supplied key uses a read-only projection of
already materialized parameters with assignment conversions. Omitted
defaults and computed keys share the INSERT candidate observer instead
of replaying defaults. The composite case omits a leading tenant key.
Identity consumption on a rejected batch requires a separate probe.

### Identity allocation order in bulk requests

Measured on SQL Server 2022 and 2025 with SqlBulkCopy. A heap and a
nonunique index preserved input order. A single independent unique
index, UNIQUE constraint or primary key assigned identities in key
order, including DESC. This is observed execution behavior, not an
ordering guarantee for arbitrary plans. The two-column test combines
case-insensitive Unicode text, descending BIGINT above 2^53, a negative
identity increment and two batch sizes. A rejected batch retains the
allocation through the conflicting key in that order. Checking the
next insert after COMMIT or XACT_ABORT rollback exposes this difference.

Order rows inside the schema-validated write scope using planner keys,
then generate replay SQL from that order. A local archive round trip
checks 205 rows across the 200-row statement boundary and the next
identity. Counter-only side effects of failed requests still need
archive and replication verification. Multiple independent unique keys,
filtered keys, omitted key components and input types requiring unsupported
ordering conversions currently return explicit errors for multi-row
persistent bulk loads generating identities. Temporary tables, generated
identity primary keys combined with secondary indexes, and large batches
need further live coverage.

### Clustering is independent of key constraints

The parser discarded CLUSTERED, NONCLUSTERED and table constraint
directions. New DDL persists them. Index id 1 belongs to the clustered
index, nonclustered ids begin at 2 and sys.indexes projects a heap row
with id 0 when appropriate. Existing catalogs cannot recover discarded
tokens. They keep original ids for foreign key safety and use the previous
primary-key convention when clustering is unknown. Disabling a
nonclustered PK returns an explicit unsupported error because SQLite's
constraint would continue to reject writes.

Six live SqlClient layouts on 2022 and 2025 compare the typed index and
column rows. A local reopen test checks a nonclustered FK target, a
descending clustered constraint and duplicate cluster rejection.
Unverified areas include index id reuse, legacy id 1 collisions,
temp tables, and full fidelity of ALTER INDEX operations.

### Multiple index bulk order

Supersedes the earlier single-index limitation. In the tested cases a
clustered key governs identity order. Without one, a sole unique index
orders the input while multiple unique indexes preserve input order.
A primary key on the generated identity plus a secondary unique index
therefore differs from a heap with only that secondary index. Keep
allocation retention independent of whether sorting is needed. Eighteen
live layouts and batch configurations passed per version. Filtered,
omitted and conversion-dependent ordering remain limited.

### Index id reuse after DROP

Creating ids 2 and 3, dropping 2 and adding another index yielded 2
on both references, while MAX+1 yielded 4 locally. CREATE INDEX and
ALTER TABLE ADD UNIQUE now take the first free id above 1 without
renumbering live keys. Ten live index layouts passed on each version.
Legacy nonclustered keys already occupying id 1 remain a migration gap.

### Counter-only commits and failed replay attempts

A rejected bulk operation left the next identity at 4 locally and 2
after archive replay. Separate a committed allocation plus client error
from an unsuccessful storage boundary. Journal the retained counter
using a quoted CHECKIDENT reseed, never a second execution of rejected
rows. After a full rollback, record only main-database identities that
actually advanced on surviving objects. Terminal rollback requests
cannot also publish the original writes. A driver isolation prelude
before BEGIN does not preclude atomic follower receipt at COMMIT.

A failed replay attempt previously retained generated values on each
retry (next id 5 after two attempts instead of 1). Cleanup of failed
units now discards speculative allocations. A ROLLBACK present in the
source still retains its allocations. Local evidence covers 12 archive
round trips across positive and negative increments, four successful
counter-only votes with follower receipts, disconnect and split
requests, and repeated failed local and explicit replay units.
These are storage invariants. SQL Server evidence concerns the source
allocation and transaction behavior only.

Further checks needed for attached databases, rowversion-only changes,
counter deltas in failed non-bulk statements, mixed batches that
continue writing after rollback, archive append failure and vote
rejection during rollback. Replication tests use an in-process hook.

### Bulk performance check

Local arm64 release build, LTO disabled, in-memory engine. Run
`CARGO_PROFILE_RELEASE_LTO=false cargo run --locked --release -p pockettsql-engine --example bulk_measure`.
Each cell is the median of four interleaved run medians, in microseconds
for 5,000 rows after one warmup. Each run measures ten requests including
negotiation, excluding construction of the inputs.

| Table | bd3f534 | d065515 | Row writer count |
| --- | ---: | ---: | ---: |
| Heap | 3092 | 3218 | 3205 |
| Integer primary key | 4147.5 | 4106 | 4108.5 |
| Identity primary key | 5444.5 | 5601 | 5602 |
| Identity primary key plus unique integer | 6709 | 10926.5 | 6878 |

The observer trigger on a fully supplied secondary key accounted for
most of the regression. RowWriter issues a single insert per attempt,
so the failing position gives the consumed prefix. Keep the inner
savepoint for counter retention and the observer for omitted keys.
The remaining variation ranges from -0.9% to +3.7% relative to the
baseline. This is a local microbenchmark, without network, WAL, client
encoding or competing sessions. No inference about SQL Server speed.

### OEE event composition campaign

OeeIntervalCampaign uses seeds 1729, 40403 and 90001 with eight data
replacements per seed. Stops include near-boundary starts, overlapping
intervals, equal start times and missing ends. For each replacement,
compare the event-level clipped interval and preceding coverage, the
unfiltered report, and three prepared executions (partial, empty, full)
on a reused SqlCommand. The full prepared report must match the direct
report on the reference. Compare ordered typed cells including decimal
limbs and timestamp ticks, column names, types, lengths, precision, scale,
nullability and input row counts. On result divergence reduce the event
list without renumbering events or changing the parameter cutoff.

Both SQL Server 2022 and 2025 matched on all 24 datasets per reference
(120 ordered result sets each). This checks a fixed shift schema using
temporary tables and SqlClient. It does not establish parity for other
date precisions, calendars, execution plans or client drivers.

### MARS attention while waiting for locks

Previously the SMP loop awaited execution before reading the next frame. This
acknowledged attention after a blocked UPDATE had already run (durable 111
instead of 11). Keep a single engine owner per connection, poll the same
in-progress frame across worker completions and route attention by SID.
Discard queued work for a cancelled SID and interrupt the active owner on
disconnect. Use the direct path's transaction and error encoder for attention.

SqlClient against both SQL Server 2022 and 2025 matched row/schema waits
crossed with batch/RPC while a sibling reader retained 32 large rows. This
covers autocommit. Still verify overlapping explicit transactions, queued
cancellation, FIN/reuse, timeout diagnostics and independent bulk contexts.
Serialized execution does not establish SQL Server interleaving parity.

### Local write scope and MARS transaction cancellation

A TEMP-only write previously reserved the main SQLite writer. Deferred storage
now preserves rollback scope without that reservation. Staged persistent writes
still require the writer. Avoid speculative catalog reads which also pin the
shared schema. SQLite shared-cache DDL prevents compilation of even ROLLBACK,
so retain cleanup programs on the owning connection independently of the LRU.

On SQL Server 2022 and 2025, compare the 32 combinations of schema/row wait,
batch/RPC, explicit SqlTransaction/autocommit, XACT_ABORT, and TRY/CATCH.
Commit surviving transactions and count prior TEMP rows. An additional test
churns 96 projections to evict cached statements. All 33 matched in memory and
with a fresh POCKETTSQL_TEST_DATA_DIR per server (full synchronous mode).

Reading #prior itself during churn pinned the shared schema through an RLS
lookup. Policy targets must belong to the persistent table catalog. Skip the
lookup for session-local IDs. The extended 34-case matrix matched both
versions in both modes, including the VALUES and #prior variants.

Pending: exercise temporary identity and rowversion retention under DDL,
and transaction rollback during connection reset and disconnect.

### Preserving temporary allocations across attention

Schema contention can also prevent preparing counter reads and writes. Under
XACT_ABORT this reused an already observed identity (11 rather than 14) and
rowversion after rollback. Keep read, rewind, retention and commit programs
with the connection. Refresh the available TEMP counters after rollback,
retaining only surviving object IDs. Persistent counters retain their separate
catalog and replay handling. The MARS matrix now includes increasing and
decreasing identities and verifies strict advancement of 8-byte rowversion
tokens (absolute tempdb counters vary independently across servers).

### Transaction lifetime at MARS batch boundaries

SQL batches and RPCs leaving a new transaction active under MARS must
roll it back and report 3997. Capture the starting descriptor after any
connection reset and compare descriptors at completion. A transaction
inherited from a client TM request must survive ordinary statement boundaries.
OBJECT_ID performs catalog access, so it participates in the binder's
statement-wide XACT_STATE decision even if the status expression comes first.

SessionLifetime.cs exercises explicit batch/RPC and implicit transactions,
both MARS settings and physical disconnect versus pool reuse. Compare results
and diagnostics, state before closing, physical connection reuse, local table
visibility after reopening, committed rows and subsequent allocations.
All ten scenarios matched 2022 and 2025 in memory and on disk. Graceful close
does not establish abrupt disconnect behavior. Pending: cancellation during
batch-owned transactions, queued sibling requests and partial SMP frames.

### Abrupt socket loss

Disconnect.cs uses a loopback TCP relay to reset the upstream socket while
a client command is outstanding and a prior insert has returned an identity
and rowversion inside an explicit transaction. No client rollback or attention
is sent. Compare the next independent writer's row count, surviving rows,
identity and stamp advancement. Both MARS settings matched SQL Server 2022
and 2025 in memory and on disk. This does not establish behavior during
commit, crash recovery, or partial frame delivery.

### Commit transport boundaries

After a successful transactional insert, parse complete post-login TM frames
in the test relay. Cut before the last header byte, before the last body byte,
or withhold the server's response. Both incomplete requests rolled back.
Loss of the response left the insert committed despite a SqlClient exception.
Compare client error numbers, classes and states, row counts, ordered durable
values, identities and rowversion ordering from an independent writer.
All eight transport cases matched 2022 and 2025 in memory and on disk.
These deterministic boundaries do not resolve ambiguous failures during
storage sync or replication.

### Queued MARS attention

With a blocked writer and a second pending request, cancelling the queued
request used to return the right database state but omit error 3980. Use the
actual queue entry to decide whether to report pre-dispatch cancellation.
Do not synthesize that diagnostic for an active execution, an unread response
or an idle SID. MarsQueue.cs compares cancelling either writer, SQL/RPC,
autocommit/client transactions, error sequences, peer completion, transaction
state and stored values before and after connection reuse. All eight matched
2022 and 2025 in memory and on disk. Still unverified: attention racing with
a worker finishing and non-DML interleaving across more than two active SIDs.

### Attention versus MARS batch rollback

A trailing batch rollback diagnostic used to hide the original attention.
The lock manager now identifies schema probes separately from execution
waits. When the batch owns an open transaction, an interrupted statement
reports 3997 with the original termination flag. A schema probe keeps the
pre-execution cancellation diagnostic. An already aborted transaction is
not rolled back again. WAITFOR independently tests execution without a DML
termination INFO. The ten batch-owned cases matched 2022 and 2025 in both
storage modes. Still test compilation after prior writes and nested RPCs.

### MARS transaction ownership with open readers

The previous implementation discarded ALL_HEADERS and let an independent
request commit writes despite an outstanding reader. Both references abort
the transaction with 3981, including when all rows fit one packet. Parse the
descriptor and outstanding request count before dispatch. Require exclusive
access at the engine boundary for physical COMMIT (state 1), SAVE (2) and
rollback to a savepoint (3). Full rollback remains legal. Reject malformed or
ambiguous MARS transaction header lists before execution. Exact diagnostics
for malformed clients remain unverified.

Nested depth follows logical batch completion. A flow-controlled reader can
publish its earlier @@TRANCOUNT when its last packet leaves the server. Apply
this only to the same still-active transaction. MarsTransaction.cs checks TM,
SQL, RPC, dynamic SQL, nested operations, closed, drained and unread readers,
transaction state and the rows observed by an independent connection. All 19
matched both 2022 and 2025 in both storage modes. Pending: other execution
environment fields, mismatched descriptors, non-SqlClient clients, and
interleaving with more than two siblings.

### CONTEXT_INFO payload and assignment

Bind once and preserve the source type until SET CONTEXT_INFO has validated
the untruncated value. The original target-first conversion accepted NULL,
silently cut 129-byte input and widened INT to eight bytes. SQL Server 2022
and 2025 returned 128 bytes for 0xDEADBEEF (four bytes plus 124 zeroes).
Two local assertions previously required four bytes. Both now assert every
byte of the reference result. Empty binary clears the context. NULL, oversized
and incompatible input report 2743 state 3 and preserve the previous value.
ContextInfo.cs compares 38 assignments including decimal precision, GUID
byte order, money, integer widths, binary limits and invalid inputs.

### MARS execution environment

Publish SET fields and context bytes using the same completion order as
transaction depth. Keep locks, transaction viability and storage shared.
A still-streaming DATEFIRST change previously changed a sibling's weekday
from 7 to 5. Seven environment cases test small and flow-controlled results,
draining versus closing, competing SET batches, XACT_ABORT, NOCOUNT,
DATEFIRST, weekday arithmetic, LOCK_TIMEOUT, TEXTSIZE and CONTEXT_INFO.
All seven plus the 38 assignment cases matched both versions in memory
and on disk. Database context, cursor state, global variables and settings
outside this matrix require separate verification.

### Database scope, local storage and prepared handles

A streaming MARS batch running USE B redirected a sibling's INSERT from A
to B before completion. Include the pinned database in the published
environment. Restore it inside the blocking worker before dispatch. Never
publish an environment that failed restoration. The same switch operation
handles ordinary USE. Transfer the private SQLite TEMP schema (including
identity state) before replacing a connection and retain session metadata.
TEMP transfer is proportional to the size of the schema and its data.
Large TEMP workloads still need profiling. Switching inside an active
transaction remains explicitly unsupported.

Keep a prepared handle until unprepare or session reset. Check its database
handle, ANSI_NULLS and QUOTED_IDENTIFIER before fast or regular RPC dispatch.
An incompatible context returns 586 state 2. A missing handle remains 8179.
The original handle becomes usable when its context is restored. ARITHABORT
and DATEFIRST changes did not invalidate it. Nine database cases and eight
SET cases matched both reference versions in both storage modes, including
independent inspection of rows in two same-named tables. Default schema
changes, drop/recreate under the same database name, security context
switching and cursor handles still require verification.

### Batch globals and local cursor lifetime

The last completed MARS batch supplies row count, error, identity and fetch
status to the next batch. A materialized but undrained result must not
publish those values early. Local cursor bindings expire at batch exit,
while the last fetch outcome survives. Both references started with fetch
status zero and returned minus one after an out-of-range fetch.

Six SqlClient cases matched SQL Server 2022 and 2025 in memory and on disk.
They compare typed observations before, during and after a reader and the
stored identity sequence after sibling writes. Error values were zero in
these cases. Nonzero errors, mixed global/local cursors, nested cursor
output parameters and cancellation during fetch still need separate probes.

### Explicit conversions between numeric and modern temporal types

Binding checks both static types before lowering CAST, CONVERT and their
TRY forms. Runtime value conversion cannot distinguish a typed null from
an untyped null. TemporalConversions compares 320 typed-null expressions
per reference across ten numeric types and date, time, datetime2 and
datetimeoffset in both directions. Both 2022 and 2025 matched. Legacy
datetime and smalldatetime are deliberately outside this restriction.
Other type pairs and implicit assignment require separate coverage.

### Statement errors and subsequent observations

Compiled reads, immediate and deferred compiled writes, and the statement
interpreter now share failure accounting. Fallback and queued work do not
publish successful completion. The rule for continuing a batch cannot
determine the row count. For example, 213 preserves the previous count
whereas 8134 clears it even after a partial projection. Error 245 lacked
termination INFO in the tested INSERT and UPDATE shapes. Missing temporary
objects returned 208 state zero, unlike the permanent table control.

MarsErrors matched both reference versions on 42 cases in both storage
modes, comparing ordered SqlClient diagnostics and two subsequent reads of
session globals, transaction state and table cardinality. Pending work
includes errors in parameterized RPCs, bulk conversion diagnostics,
triggers, and errors under nondefault SET options. More error classes
need phase-specific evidence before extending the row count rule.

### Reusing RPCs after statement failures

RpcStatementState compares successful execution, failure, and successful
reuse of one SqlCommand. It captures ordered diagnostics, records affected,
returned values, transaction globals, and every stored key after each call.
All 32 combinations of MARS, preparation, table lifetime and operation
matched 2022 and 2025 with both storage modes. This covers integer inputs
with duplicate keys, division and tinyint overflow.

### Bulk constraint enforcement and trust

INSERT BULK carries CHECK_CONSTRAINTS through negotiation. Without it,
ordinary persistent targets skip CHECK and outgoing FK validation only
during the row write. Uniqueness and nullability remain enforced. The
catalog marks enabled constraints untrusted even when all inputs satisfy
them. SQL Server retains that change across duplicate key failures,
savepoint rewinds and user rollbacks. The row savepoint is nested under
the trust write. On transaction rewind the engine reapplies trust loss by
catalog, parent and constraint ID under the writer lock.

BulkCheckState matched 18 SqlClient cases on both 2022 and 2025 in memory
and on disk. It compares stored values, diagnostics, subsequent INSERT
enforcement, globals, and the enabled and trusted bits. It covers both
one-row and whole-request batches. Conversion error 245 and constraint
error 547 have different trailing INFO behavior.

Unchecked constrained loads requiring a replay journal are rejected because
a plain INSERT journal cannot represent disabled validation and trust loss.
Temporary tables, disabled constraint mixtures, concurrent DDL, interrupted
loads and replication of trust effects still need separate validation.

### Bulk validation cost on unconstrained loads

Local arm64 release build with LTO disabled, using bulk_measure as above.
Eight run medians per version in alternating ABBA blocks, 5,000 rows per
request. Timings are microseconds. These four tables have no CHECK or FK
and measure the cost of determining whether enforcement must change.

| Table | 7c5bceb | ea0fe62 | Change |
| --- | ---: | ---: | ---: |
| Heap | 3097 | 3094 | -0.10% |
| Integer primary key | 4078.5 | 4101 | +0.55% |
| Identity primary key | 5515 | 5444.5 | -1.28% |
| Identity plus unique key | 6799.5 | 6842.5 | +0.63% |

The differences are small in this sample. It does not measure repeated
single-row batches, constrained loads, storage latency or concurrent loads.

### Default expressions at write boundaries

The catalog previously stored Rust Debug output for inline defaults and
the DDL lowerer discarded expressions requiring bound parameters. The
binder now resolves one executable default for explicit DEFAULT, omitted
columns, and bulk NULL substitution. Legacy rows recover defaults from
physical column metadata or fail explicitly. KEEP_NULLS applies only to
supplied fields. The journal emits DEFAULT for substituted values. The
diagnostic projection must not evaluate generated defaults twice.

BulkNulls and DefaultAssignments matched 19 cases against both references
in disk mode. Tests include missing and supplied columns, mixed NULL and
empty strings, arithmetic, escaped strings, batch size, and defaults added
after CREATE. Public metadata rendering is a separate pending check.
Nondeterministic replay, legacy schema upgrades, default expression type
coercion, and sequence allocation under failure need further coverage.

### Default constraint metadata

Store the declared name and T-SQL definition separately from executable
storage expressions. The parser preserves original tokens for forms without
a canonical renderer. sys.objects and sys.default_constraints now agree on
named defaults, and INFORMATION_SCHEMA and system procedures read the public
definition. Catalog initialization adds nullable metadata columns to old
databases. An old definition that was never recorded remains NULL. Previous
explicit names cannot be distinguished from generated ones on those rows.

DefaultMetadata matched eight expressions across CREATE, ALTER ADD COLUMN
and ALTER ADD CONSTRAINT on 2022 and 2025 in memory and on disk. Tests check
explicit names, system naming flags, column IDs and exact definition strings.
Generated names are engine-specific. Complex functions and nested operator
parenthesization have not been exhaustively verified.

### Default constraint lifecycle and diagnostic scope

ALTER ADD DEFAULT previously overwrote an existing binding and reported
success on missing columns. Validate column eligibility, existing bindings
and schema names before modifying storage. DROP resolves the exact catalog
column and removes a physical default only if its generated suffix matches
the SQLite column metadata. The DDL savepoint protects both changes.

Constraint failures preserve primary and summary diagnostics for TDS.
Same-scope binding failures escape TRY, whereas a caller catching EXEC
observes the final 1750 diagnostic. Name collisions are catchable locally.
DefaultLifecycle matched 18 cases per reference in memory and on disk,
including exact uncaught messages, post-error writes, computed columns,
and rollback of DROP with an unrelated quoted default.

Pending checks include CREATE-time duplicate constraint names, multiple
actions targeting one column, stored procedures, embedded diagnostic
chains, and safe removal on tables with incoming foreign keys.

### Constraint declarations share a statement namespace

CREATE TABLE and ALTER TABLE now collect explicit constraint names before
publishing DDL, check for duplicates within the statement, and resolve
external conflicts in the target schema. Repeated inline DEFAULT clauses
are retained as invalid declarations for binding. Each ALTER ADD item is
parsed independently. Later changes see earlier default bindings inside
the DDL savepoint.

DefaultCreation matched both 2022 and 2025 across 26 cases in memory and
on disk. The suite compares ordered diagnostic numbers, severity and
state, surviving columns, and both target and pre-existing defaults. Cases
include mixed constraint kinds, case variants, separate schemas and mixed
column/constraint additions. Nondefault database collations and the
precedence of simultaneous unrelated binding errors remain unverified.

### Character-to-integer conversion and write diagnostics

Character operands use one integer parser for storage functions and typed
numeric coercion. SQL spaces are accepted around the value and after a
sign. A sign alone yields zero. Narrow targets check signed INT bounds
while consuming digits, then validate the target range after syntax.
This distinguishes malformed suffixes from accumulator overflow. Numeric
operands retain their separate arithmetic diagnostics.

A column rewrite has its own diagnostic origin. Error 241, 245 or 8114
on a rewrite includes termination INFO even when the same assignment in
INSERT or UPDATE does not. Overflow and division by zero report INFO on
the tested writes. TextIntegers compares 368 scalar expressions and
WriteDiagnostics compares 12 INSERT SELECT, UPDATE and ALTER sequences
against both versions. Exact message wording, alternate collations and
session-specific arithmetic settings remain open.

### Typed default assignment

Store both the source type and the lowered expression for newly bound
defaults. Apply the ordinary checked assignment to the destination column
at use time. This avoids accepting invalid stored cells that would fail
only when read. Binary parameters in DDL now retain their bytes.

DefaultCoercion matched 26 cases per reference, including numeric
overflow, decimal precision, fixed widths, dates, explicit input and
defaults. A local two-reopen test separately checks failed bulk atomicity,
KEEP_NULLS, exact decimal and binary persistence. Legacy untyped defaults
lack a reliable source type. Column backfill and generated values in
replication still need independent verification.

### Text-to-integer diagnostics

Carry the ANSI/Unicode source family through integer casts. SQL Server 2022 and
2025 agree on the six TextIntegerMessages probes (both literal families).
WriteDiagnosticsBigintLiteral also confirms 8114/16/5 on malformed BIGINT
writes with the previous row intact. Empty result sets before CATCH are
skipped by this message probe, so it does not establish result-stream parity.

### Adding columns with defaults

Keep the default in the catalog. Nullable additions without WITH VALUES
leave existing rows untouched. Required additions and WITH VALUES use the
same typed assignment as later inserts, during the atomic table copy,
before reinstalling triggers. This copy costs O(rows) and inherits the
rebuild restrictions on dependent objects. DefaultBackfill compares old
and new cells, failed DDL and follow-up writes against SQL Server 2022 and
2025 (12 cases per version in memory and on disk). Pending coverage includes
sequence defaults, incoming foreign keys and defaults on existing columns.

### Row identity during backfill

A user column named rowid received physical identifiers 1 and 2 instead
of 9 and 9 during a successful copy. Choose an alias unshadowed on both
sides. Empty tables skip evaluation. Integer literals assigned to integer
targets use checked assignment before native ADD, preserving incoming
cascades without a DROP. Nonconstant defaults on referenced tables still
require a safe rebuild strategy. SQL Server accepts WITH VALUES for a
default on an existing column without modifying historical NULLs.
DefaultBackfill now passes 20 cases in memory and on disk against both
2022 and 2025, including a child row protected from cascade deletion.

### Referenced tables during additive copies

The earlier restriction on nonconstant defaults is lifted for additive
copies in main. Preserve the existing columns, evaluate the checked
expression before the swap, suppress SQLite DROP cascades only during
replacement, restore indexes and check incoming foreign keys before
releasing the schema savepoint. Other referenced rewrites remain guarded.
The 24 DefaultBackfill probes passed in memory and on disk against SQL
Server 2022 and 2025. They now exercise NEWID cardinality, conversion
failure, invalid child insertion and a subsequent cascading delete.
Catalog fault injection covers a failed rename and a missing parent key.
Remaining checks include nested transaction rollback, composite and
self-referencing keys, and the cost of validation on large child tables.

### Self-referencing keys during CREATE

Stage the table, columns and ordered primary index inside the schema
savepoint before resolving foreign keys. Both physical and catalog
declarations consume one ordered list of foreign keys. This fixes the
missing-object error on composite self-references. BackfillTransactions
passed six on-disk comparisons per version (2022 and 2025), including
explicit and implicit self-reference targets, commit, rollback, transaction
state and subsequent rejected parent deletion. These cases cover row
values and field counts, without proving full metadata or lock parity.

### Statement completion without a row count

Comparing complete reader metadata and RecordsAffected exposed a false zero
on ALTER despite matching rows and transaction state. ExecOutput::Done
represents completion without a count. Both TDS encoders now share the
DONE_COUNT decision. Embedded clients matching ExecOutput exhaustively
must handle this new variant. The SQL batch and parameterized SqlClient
probes return -1 for DDL and 0 for empty DML on both reference versions.
BackfillTransactions now includes full result traversal and column names,
types, sizes, precision, scale and nullability. Raw command tags, NOCOUNT
in nested calls, scalar return values and mixed client behavior need more
coverage. The encoder test compares the two local paths, not oracle bytes.

### Scalar execution counts

RoutineCounts reproduced the spurious zero on EXEC of a scalar function.
Use the same uncounted completion as DDL. Direct and parameterized paths
now match both references across the scalar call, a NOCOUNT procedure,
outer writes, explicit NOCOUNT changes, a zero-row delete and final count.
This does not yet test return status binding on a native RPC.

Result sets follow NOCOUNT as well: with it on, the end of a SELECT, an
OUTPUT clause or a FETCH carries no count. Both TDS encoders used to add the
number of rows. RoutineCounts compares StatementCompleted events and
RecordsAffected for batches and RPC calls against both reference versions.

### Native RPC function results

SqlClient receives a typed unnamed return parameter from a scalar function
and an INT status from a procedure. Treating both as RETURNSTATUS wrapped
BIGINT, dropped decimal scale and substituted zero for strings and NULL.
ExecOutput::ScalarReturn separates the two throughout dispatch and TDS.
The shared serializer rejects malformed procedure statuses. Procedure
return conversion overflow also carries message 282 in SqlError.trailing_info.
NativeReturnStatus compares six cases across both routine kinds against
2022 and 2025. Other clients, local EXEC assignment failures and procedure
warnings on successful NULL returns still need coverage.

### EXEC output copy-back

SQL Server copies OUTPUT parameters in caller order. A failed conversion
raises 8114 state 2, leaving earlier successful assignments intact and the
status variable unchanged. Function/status assignment conversion failure
instead preserved the caller value with @@ERROR zero in the tested cases.
Emit only requested procedure outputs and never store an unconverted value
under a conflicting type. ExecAssignments and ExecOutputOrder passed 11
cases on both references, including reversed names, positional calls with
only one OUTPUT and overflow on both sides. Mixed cursor and scalar outputs,
non-numeric conversion failures and remote execution remain unverified.

### Parameter direction before execution

An input-only declaration previously accepted OUTPUT and ran the body,
including INSERT. Parse dynamic SQL signatures with the procedure grammar,
keep the direction in CachedVarDecl and validate resolved slots before
initializers or execution. Local DECLARE no longer consumes OUT. Both
references returned 8162/16/2 without inserting a row. OutputDirection
and PreparedDirection cover text and RPC procedures, sp_executesql,
sp_prepare/sp_execute, sp_prepexec and scalar functions. The TDS fast
decoder declines output requests. Outstanding checks include direction
precedence with multiple argument errors, aliases and table parameters.

### Conversion at routine boundaries

Resolve directions and conversions in formal order. Input conversion uses
8114 state 5 during first binding, state 1 on reuse, versus state 2 during
output copy-back. ParameterFailures, RpcParameterFailures,
UnusedParameterConversion and CachedPredicateConversions exercise both
SQL Server references. Repeated failed calls stayed at 5 until a valid
binding. A second connection then saw 1, switching ANSI_WARNINGS off
produced 5 and restoring it brought back 1. The explicit alias and unused
argument probes and cached predicate oracle supersede the older local
220/245 expectations. No procedure rows may be inserted on failure.

Bounded shared signatures retain parsed procedures or dynamic declarations,
never session values. Alias resolution still consults the current catalog.
The signature cache is an approximation of SQL Server plan residency.
Exact eviction, long signatures, transactional DDL, mixed fast/general plan
reuse, and source widths erased by the compact fast RPC representation
still need investigation. The fast path uses its actual compilation stage.

### Source type retention in the compact RPC decoder

The extended CachedPredicateConversions test reproduced four wrong source
names after an initial valid SELECT. The decoder and borrowed argument
representation now distinguish small and large integer families, REAL
and ANSI strings. Both SQL Server profiles agreed with the revised errors.
Borrowed ANSI text must arm the same statement cleanup as Unicode text.
Fixed-width character and binary source tags still require separate probes.

### Literal normalization and MAX

The SQL batch fast path was narrowing Unicode literals to 4000 UTF-16
units. Exact equality missed existing 4001- and 4030-character values.
Choose MAX for long synthetic parameters in both SELECT and DML. Keep
ANSI literals distinct while parsing explicit sp_executesql arguments.
LiteralNormalization tests compare exact matching and stored strings,
including a 4000-character prefix collision and subsequent DELETE, on
both reference versions. Long numeric literal inference remains open.

### Exact numeric identity and literal binding

Keep NUMERIC (108) and DECIMAL (106) distinct in declared types, persisted type
specifications and TDS while sharing the exact decimal value domain. Integer
constants outside INT must reach the numeric literal binder. Do not infer BIGINT
from a successful host i64 parse. Preserve ANSI strings during DML normalization.

SQL Server 2022 and 2025 agreed on the 22 expressions in LiteralStorageTypes,
each observed directly and after a single-row VALUES insert. The latter gave
INT precision to integer operands in mixed decimal arithmetic. The current
single-row inference is provisional. Check parameterization eligibility for
batch, variable, multi-row, procedure, UPDATE and query hint contexts. Verify
aggregate and set-operation type identity separately. Old persisted DECIMAL
specifications cannot recover a discarded NUMERIC spelling.

### Decimal result families in composition

The precision and scale calculation is shared. Result type identity depends
on the operation. Preserve the source family through SUM, AVG and unary
numeric transformations. For sets, retain the left fixed-point family.
For CASE and COALESCE, use the right family if its shape spans the merged
domain. ExactTypeComposition compares 25 result rows for each of four family
pairs against both SQL Server 2022 and 2025, including crossed shapes,
equal shapes and exact result bits. Further probes should cover multi-branch
expressions, scale reduction at precision 38, windows and persisted views.

### Exact aggregate domains

SUM and AVG now share result type inference across binding and planning.
Money AVG truncates toward zero at scale four. A six-place decimal average
followed by a money conversion incorrectly rounded positive and negative
remainders. Native partial aggregation must delegate fixed-point and DISTINCT
SUM/AVG to the typed path until it supports exact state and deduplication.
ExactWindowViews passed on SQL Server 2022 and 2025 for four input families
across grouped, window and view queries. Pending checks include accumulator
overflow, parallel grouping and moving frames with cancellation.

### Aggregate validation and legacy large objects

Validate aggregate input domains before execution, including empty tables.
Keep TEXT, NTEXT and IMAGE distinct from MAX types in parser, catalog, binder
and wire metadata. Both reference versions returned error 8117, severity 16,
state 1 for invalid aggregate operands. AggregateDomains compares four functions
across 17 domains. LegacyLobIdentity compares SqlClient type names, bytes,
Unicode and NULL values. This does not verify updatable text pointers, legacy
LOB mutation operations, all collations or bulk paths. Older databases that
serialized these declarations as MAX cannot infer the original spelling.

### Intermediate overflow and streamed failure

A fitting final sum does not prove its prefixes fit. Check the accumulator
on each step for integer and money SUM and AVG. Ordered native workers retain
both prefix extrema and translate them by the preceding worker's sum. Raw
rowid partitioning requires a widened bound that fits for any traversal order.
The inline TDS batch now consumes the same output stream as the worker so
complete rows before a projection error survive.

AggregateOverflow checks values emitted before 8115, class 16, state 2 for
INT, BIGINT, MONEY and NUMERIC(38,0) on 2022 and 2025. Only the ordered window
has a specified input order. The scalar case records observed behavior for
this indexed fixture. Investigate eager join preaggregation, alternate scan
orders, removal from sliding frames and arithmetic session settings separately.

### Arithmetic session policy

SQL Server 2022 and 2025 agreed on all eight combinations of ANSI_WARNINGS,
ARITHABORT and ARITHIGNORE for the ArithmeticSettings projection matrix.
Only when both ANSI_WARNINGS and ARITHABORT were off did arithmetic faults
yield NULL. ARITHIGNORE alone did not suppress 8134 for SELECT 10 / 0.
Conversion error 245 remained an error. Division and modulo both require
a representable signed quotient, including INT and BIGINT minima divided
by negative one. The native planner and bound integer operators share this
check. A cumulative SUM stayed NULL on subsequent cancellation, while a
moving frame recovered. Further verify warning tokens, DML rollback and
multi-row frame recovery at full precision beyond i128.

### Transaction failure policy

Runtime failure classification determines batch continuation, rollback,
CATCH viability and statement termination reporting. The SQL Server 2022
and 2025 ArithmeticWrites and StatementTermination probes compare committed
and provisional data, follow-up writes, diagnostic order, depth and XACT_STATE.
Conversions such as error 245 aborted the transaction even with XACT_ABORT
off. A caught conversion left it uncommittable. Arithmetic overflow and
division under ARITHABORT ON with ANSI_WARNINGS OFF differed from constraint
violations. Verify additional origins (especially RPC binding, DDL, bulk
loads, nested procedures and attention) before extending these conclusions.

### Transaction ownership and binding failures

The session transaction module owns logical scope, the storage coordinator,
statement entry, failure disposition and transition events. Session adapters
supply write and catalog events. The state machine tests enumerate all
16,384 seven-step paths over begin, commit, doom and reset using a signed
depth model. This is an internal invariant check, not SQL Server evidence.

SQL Server 2022 and 2025 distinguish failed procedure argument binding
from execution of an expression. With XACT_ABORT OFF, a bad string supplied
to a float parameter produced 8114 and let the next write run. A failing
CAST to float aborted the transaction. Supplying datetime2 to that parameter
produced 206, state 2. StatementTermination compares both TRY and uncaught
forms, the catch row, error sequence, transaction depth and surviving rows.
The initial policy incorrectly treated every 8114 as a runtime conversion.
Keep the binding origin through dispatch even when the error number matches.

Pending verification includes direct driver RPC and prepared variants,
failed physical cleanup, and isolation under writer upgrade contention.

### Storage boundaries and RPC entry

All session SQL control statements for managed SQLite transactions now
live under session/transaction. Statement boundaries own DDL trigger,
constraint validation and multi-step DML rollback. Tests cover nested
savepoints, failure of a deferred foreign key at release, and unsuccessful
scan acquisition inside an existing transaction. Snapshot pooling retains
only tracked readers or idle connections. Observing a user transaction
must never grant a scan permission to commit it.

Query Store maintenance owns an independent writer. A failed flush requeues
keys after unwinding the storage changes. Automatic flushes may be deferred
while the caller has a transaction. Explicit flush during an active scope
with dirty counters currently returns an error. This limitation has not
been verified against SQL Server. The test injects a failure on the last
stats insert and checks both the absence of a prefix and a successful retry.

TransactionBinding exercises a direct SqlClient procedure call, parameterized
EXEC and prepared EXEC with alternating valid and invalid arguments.
The direct RPC previously skipped statement dispatch, leaving an earlier
write committable under XACT_ABORT ON after 8114. Both SQL Server versions
rolled back that write. Top-level binding now enters the common failure
policy. Nested EXEC still passes through the enclosing TRY or statement.

Run the database-independent state and policy tests alongside the storage
and RPC adapter tests with the following command.

```sh
cargo test --locked -p pockettsql-engine --lib transaction::
```

Remaining work includes fault injection on rollback itself, crash/restart
between journal and storage operations, lock release and snapshot behavior
under competing writers, and differential checks with other drivers.

### Rollback refusal and session reuse

A SQLite authorizer denying ROLLBACK reproduced a successful BEGIN over
a failed internal write. XACT_STATE alone cannot represent this case.
When physical storage remains active without a logical owner the session
rejects new work and transaction-preserving resets. A full reset can return
the session to service only after rollback succeeds. An explicit owner
instead keeps its depth and becomes uncommittable until rollback succeeds.
The tests cover writer and savepoint boundaries, replica refusal, explicit
rollback retry, and both direct reset and sp_reset_connection. These are
storage safety invariants. They do not establish SQL Server error parity.

A separate fault case uses SQLite ON CONFLICT ROLLBACK to end the
physical transaction while a logical owner still exists. The failure
previously left XACT_STATE at 1. Until full rollback the owner is now
uncommittable. The test checks that a later insert cannot escape into
autocommit, then repeats the same insert after explicit cleanup.

### Abrupt process exit

The crash_restore child exits without destructors after a nested commit,
after rollback to a savepoint followed by another write, after a full
rollback and after a full commit. A fresh process opens the files and
compares ordered ledger rows with an independent replay of the SQL archive
into an empty engine. The recovered database must admit a new write.
These four boundaries do not simulate power loss or a stop between SQLite
commit and publication of the archive record.

### Timeout disposition and read visibility

TransactionTimeout runs two clients with an explicit transaction, an earlier
TEMP write and a savepoint. It compares UPDATE, DELETE, SELECT, ALTER TABLE
and a SELECT blocked during schema binding, both caught and uncaught, with
XACT_ABORT ON and OFF. SQL Server 2022 and 2025 both distinguished the phase
of error 1222. With XACT_ABORT OFF, row timeouts allowed the following
statement to run, and failed DML reported INFO 3621. A schema change timeout
aborted the transaction. A schema probe timeout ended the batch and bypassed
the local handler, even though both schema errors reported state 56.

The lock manager now probes conflicting exclusive locks for ordinary
locking read committed reads without retaining or downgrading existing
locks. This verifies timeout behavior for the direct table path. Verify
successful wakeups, plan-dependent probe coverage, joins, subqueries and
changes to a predicate while waiting before extending that claim.
A separate schedule starting a TEMP write *after* another connection takes
a schema modification lock still encounters SQLite shared-cache schema
locking in memory. The current campaign establishes its TEMP write before
the blocker takes the lock. Keep that setup-order limitation open.

### Waking a locking reader

TransactionReadWakeup holds a write on one connection while a second
connection reads the same key, both with and without an earlier TEMP write.
The read must wait and then observe the committed value, or the original
value on rollback. An initial version passed timeout checks but after a
commit read 10, 10, 11 on disk instead of 11, 11, 11. In shared memory the
row probe could prevent the writer from committing.

The transaction coordinator supplies a separate read-only statement reader
for eligible committed reads during a TEMP-only write transaction. It uses
the same cancellation flag. A successful statement may return it to the
same transaction only if no SQLite transaction is open. Schema version
changes invalidate it. A main database write, attached database, TEMP or
table variable reference, or staged operation prevents this split.
Mixed TEMP and persistent queries, cross-database queries and pending DDL
need further visibility testing.

Local unoptimized microbenchmark, 100 reads interleaved with 10 commits on
a second connection, in memory. Opening a reader per statement took
105–119 ms across three reruns. Reusing an idle reader took 5.97–6.00 ms.
This measures only the committed_reads workload on this machine.

### Archive publication and storage commit

For writes routed through the transaction coordinator with a file-backed
database, persist a pending decision before SQLite commit. Store the replay
record and token inside the same SQLite transaction as the user changes.
After restart, reconcile the token, sequence, validated history and any
partial final record before extending the archive. A conflicting record
blocks recovery. The latest receipt retains SQL text in the database.
In-memory databases have no durable receipt.

Local evidence includes subprocess termination before and after commit,
partial and complete records, conflicting tails, damaged history and an
unfinished commit callback. This covers process exit, not power loss.
Open work includes mixed batches with statement-level errors, DDL and
procedure paths outside the coordinator, live archive reconfiguration and
backup races. SQL Server parity for those paths remains unverified.

### Autocommit replay boundaries

SQL and sp_executesql now use the statement dispatcher to commit individual
writes in single batches of plain DML, SELECT and THROW. Recover statement
text from parser tokens checked against the original AST before executing
the first write. Keep the enclosing variable scope and error policy.
The local archive test compares errors 245 and 2627 with archiving off and
on, then replays successful statements into an independent database.
For these split writes, a versioned replay record carries the incoming
SCOPE_IDENTITY(), @@IDENTITY, @@ROWCOUNT and @@ERROR. Apply these after
RPC declarations and restore the replay caller's registers on exit. The
!PQL-STMT-1 format is internal to replay, not executable client SQL. Readers
must support it before writers emit it. Existing plain SQL records remain
readable but cannot retroactively recover missing session inputs.

Pending cases include dependencies across separate client requests,
failed identity allocations, assignments, compound control
flow and multiple GO batches. A SQL text log alone cannot generally
reconstruct session state or nondeterministic values.

### Retained disk snapshots and schema changes

On disk the compiled read path keeps a WAL snapshot between requests. After
ALTER TABLE on another connection it looked up the catalog and prepared the
new plan before leaving that snapshot. ADD and DROP COLUMN then returned a
raw SQLite "no such column" error, and the outdated column list could enter
the shared catalog cache under the new schema version. Compiled reads and
writes now retire a stale snapshot before plan lookup. The write epoch is
published before the schema version so that a new version always implies
retirement. CachedInsertAcrossIndexChanges failed in all four variants on
disk against both references. It passes in memory, so run both storage modes.

### Live sqlcmd differential defaults

ODBC sqlcmd starts with QUOTED_IDENTIFIER OFF. The reference rejected
filtered indexes, computed columns and XML methods before comparing them.
The harness now passes -I on both paths and reports each difference as it
occurs. Four workers run scenarios in separate databases.

### Variables across split writes

A DECLARE, SET or NOCOUNT/XACT_ABORT statement previously kept the whole
batch in one storage transaction while archiving. An error 2627 in such a
batch also discarded the INSERTs that had succeeded. Those batches now use
the per-statement boundary. Each record declares the variables its statement
mentions with their values immediately before the write, so replay does not
reevaluate a SELECT assignment against newer data. RPC parameters follow
the same rule after reassignment. The !PQL-STMT-1 format is unchanged.
Batches declaring sql_variant, XML, table, cursor or user-defined types keep
the old boundary and its data loss on error.

Float literals use scientific notation. Positional output of 1e300 is not a
valid exact numeric, which also affected RPC and bulk records.

The regression compares a source without archiving, a source with archiving
and a replica fed on a fresh connection per record, across 24 scalar types.
An exploratory matrix of 32 deliberately difficult requests still diverges
on replay in 28. Causes are registers read in a later request, transaction,
GO batch or procedure, failed identity allocations, session SET options,
temporary tables as a source, and NEWID, RAND and current time. Extending
the text record case by case does not close this class. Evaluate a row-level
record, such as an SQLite changeset, before adding more inputs.

### Archive directory ownership

A storage commit and its archive publication hold an exclusive, nonblocking
file lock across the decision. Recovery must acquire that same lock before
checking the pending decision. A second instance cannot mistake an in-flight
transaction for an aborted one. The lock file must stay in place across
uses. Backup destinations reserve it alongside the pending decision and
archive log. A stale archive handle refuses a snapshot position when the
log length has changed.

The catalog regression attempts recovery, backup position reads and a
competing append from inside a live commit callback. Subprocess crash
tests also exercise lock release on exit. This does not provide fencing
against removal of the lock file by an external actor, filesystems without
reliable local locks, or switching to another directory during a request.

## Physical storage contention between sessions

SQL Server sessions working on different objects do not block each other.
SQLite admits one writer per file, and the shared-cache memory databases of that
time (see "Databases in memory") rejected access to
`sqlite_master` and to the catalog tables at once while another connection changed
them. These rejections reached clients as error 50000
(`database table is locked`), and `DROP DATABASE` failed with
`Restore operation already active` when two sessions dropped different
databases at the same time.

- The engine now waits and repeats a statement that failed only because of
  such a lock. `LOCK_TIMEOUT` and attention end the wait. Without a timeout it
  ends after 30 seconds with error 1222. Compound statements and procedures are
  never repeated, because each nested statement waits on its own.
- `CREATE DATABASE` repeats its individual catalog steps. `DROP DATABASE` and
  database renames exclude restores but no longer exclude each other.
- A DDL statement compiles its rollback before it starts. Another connection's
  schema change could previously prevent the rollback from compiling and leave
  the session inside an unknown SQLite transaction.

The wait does not remove the single-writer limit. A session that keeps an
explicit write transaction open still blocks writers of unrelated tables, and
on disk a transaction whose read snapshot is stale reports 1222 without waiting.
The tests in `concurrent_databases.rs` run six sessions in memory and on disk.

## Conversion of typed values to text

Character conversion used the canonical storage string of a value, so the
source type and the style were lost. `CAST(@datetime AS varchar)` returned
`2024-02-09 03:05:00.000` where SQL Server returns `Feb  9 2024  3:05AM`.

- `pockettsql-types/src/text.rs` is now the only place that renders dates,
  numbers, money, floats and GUIDs as text. It implements the date styles
  including the Hijri calendar, the float and money styles, and the separate
  outcome of every source type when the target is too narrow.
- CAST, CONVERT, assignments, PRINT, FOR JSON and the implicit conversion of
  character function arguments all pass the source type to it.
- `+` follows type precedence. Text next to a number or a legacy date is
  converted to that type, and the length of a character result is the sum of
  its operands instead of `nvarchar(max)`. Pairs without a meaning raise 402,
  206, 257 or 8117.
- DATEADD, the `FROMPARTS` functions, SWITCHOFFSET, TODATETIMEOFFSET and
  AT TIME ZONE keep the type and scale of their input. DATEADD previously
  dropped the offset of a datetimeoffset and turned a time into a datetime2.
- An implicit conversion from sql_variant raises 257 or 8116 instead of
  exposing the storage envelope.

The rules were read from SQL Server 2022 and 2025 with a typed SqlClient probe
that compares column types, values, errors and completion counts. The scenarios
in `corpus/text_conversion.rs` are part of the live differential run.

Known differences: money arithmetic is typed as decimal. `GETDATE()` is evaluated for each row, not once per statement.

## FOR XML documents

Result sets and scalar subqueries used different writers. The common
`STUFF((SELECT ',' + s ... FOR XML PATH('')), 1, 1, '')` form did not escape
markup and ignored aliases, DISTINCT and TOP.

- `pockettsql-catalog/src/for_xml.rs` now renders RAW, AUTO, PATH and EXPLICIT for
  both. It covers name encoding, node tests, `data()` separators, nested XML
  values, whitespace entities, `XSINIL` and errors 6800, 6809, 6829, 6850, 6852 and
  6864.
- Without `TYPE` a subquery is `nvarchar(max)` and a result set is `ntext`. A
  query without rows returns no document for FOR XML and FOR JSON. The completion
  count is the number of source rows.

The 47 dedicated FOR XML probe batches match SQL Server 2022 and 2025, including
column types. AUTO assigns an unqualified column of a join to the preceding table.

## Money, assignment and numeric conversion

- `$1/3` was integer division. A currency literal now has type `money`, and money
  arithmetic keeps four decimals, rounds products and truncates quotients.
- `SET @x op= value` had its own arithmetic, which turned float operands into
  integers. The parser now lowers it to `@x op value`. `&=`, `|=` and `^=` work.
- Variables take their declared type by the rules of CAST. Before, a `varchar(5)`
  variable could hold a longer string.
- `pockettsql-types/src/convert.rs` converts to numeric types, and from numbers to
  datetime, by source type. It selects rounding, overflow checks and the error.
- A datetime counts ticks of 1/300 second. Its sub-second parts, differences and
  comparisons with datetime2 use the tick. DATEDIFF counts crossed boundaries.

The 183 conversion batches differ from SQL Server 2022 only in one missing error
3621. Known differences: an UPDATE does not carry a variable from row to row and
reads `SET @x = column = value` as a comparison.

## Timestamps and the clock

- SQLite compares the text of a timestamp. A `datetime2(0)` literal was stored as
  `10:00:01` and a parameter as `10:00:01.000`, so `WHERE c = @p` found no row.
  Only scale 3, and some values of scale 7, matched. All producers now write one
  form, which does not depend on the scale. A file from an earlier version is
  rewritten once when it opens; `PRAGMA user_version` records it.
- A matrix of 90 scale and value pairs with 13 comparisons each (variable, key,
  other scale, DATEADD, IN, range, aggregate) now agrees with SQL Server 2022.
- A statement reads the clock once. GETDATE and SYSDATETIME return one value for
  all rows; a function body reads the clock again, as on the server.
- Period columns take the transaction start at the scale of the column. A row
  version with equal start and end stays in the history table, but
  `FOR SYSTEM_TIME` does not return it.
- Defaults of a temporary table were stored without conversion to the column type.

## Temporary table declarations

- `ALTER TABLE #t` reported error 208. It now builds new storage from the changed
  declaration, copies the rows and removes the old storage in one savepoint, so a
  rollback restores the previous table. `OBJECT_ID` changes with each ALTER TABLE.
- Table-level CHECK constraints of temporary tables and table variables were
  ignored. They are enforced now.
- Errors 515, 547, 1505, 2601, 2627 and 2628 name the table, constraint and
  duplicate value. The digits of generated names differ from the server.

## Variables in UPDATE

- `UPDATE t SET @x = @x + a, b = @x` read the variable once, so every row had the
  same value. Rows are now evaluated one at a time in clustered-key order: first the
  variables, then the columns. Subqueries, WHERE and OUTPUT read the old value.
- `SET @x = column = value` compared the column with the value. It now assigns both.
- `SET column = DEFAULT` stored NULL. It now stores the column default.
- `MERGE ... SET column += value` and DEFAULT in a MERGE action failed to parse.
- Aggregates and window functions in the wrong clause returned an internal SQLite
  message. They now return errors 130, 144, 147, 157, 162, 1015, 4108, 4109 or 5310.
  `HAVING` without GROUP BY and without an aggregate in the select list works.
- Known differences: the server can choose a nonclustered index for the row order;
  after a constraint error the variable has the value of the last row, not of the
  failed row; an INSTEAD OF trigger sees column values from the old variable value.

## Binary values of typed data

- `CAST(x AS varbinary)` returned the bytes of the text form for decimal, money,
  float, temporal and uniqueidentifier values. `pockettsql-types/src/binary.rs` now
  writes and reads the layout of the server for each type.
- Numbers keep their last bytes when the target is short; decimals, dates and
  uniqueidentifier keep the first bytes; time, datetime2 and datetimeoffset report
  error 8152. A binary value that has no valid layout reports 210, 241 or 8114.
- Comparisons, arithmetic, CASE, COALESCE, IIF, UNION and VALUES give a binary operand
  the type of the other operand. Before, `WHERE varbinary_column = 6` found no row.
- Type pairs without a conversion report 206, 257, 402, 403, 529 or 8117.

Known differences: `CHECKSUM`; the comparison of a `tinyint` constant with a longer
binary constant; the nullable flag of COALESCE and GREATEST with a binary argument.

## Undeclared variables

- A batch ran the statements before an undeclared variable, and an undeclared
  variable in a branch that did not run was no error. The parser now records each
  variable, and `pockettsql-parser/src/variables.rs` resolves them in text order
  before the first statement. The batch reports errors 134, 137 and 1087.
- The server reports one error for each statement and for each SELECT in it. It
  resolves the target of SET after the value, but the target of UPDATE before it.
- An unknown name with `@@` is a local variable.

Known differences: the text after a syntax error is not checked; `sql:variable()` with an unknown name reports no error 9501.

## Place and scope of errors

- Every error and message had line 1 and no procedure name. Each statement list
  now carries the line of each statement, and the innermost list that sees a
  failure sets the line and the name. The name is the text of the call for a
  procedure, the name without schema for a trigger, and empty for dynamic SQL.
- Errors that occur while a call binds its arguments have line 0.
- A module keeps the text of its batch before CREATE, because the server counts
  lines from there and returns that text from `OBJECT_DEFINITION`.
- The results that a procedure sent before an error were lost. They now stay.
- A compile error in a procedure or in dynamic SQL ends only that scope. The
  caller continues, and `@@ERROR` and the return status are the error number.
  XACT_ABORT ON, conversion errors, THROW, 1088, 2760 and 4701 end the batch.
- A trigger starts with XACT_ABORT ON. An error in it left the row in the table
  and the caller continued. It now ends the batch and rolls back. After ROLLBACK
  in a trigger `inserted` is empty but readable, and the batch ends with 3609;
  an error that the trigger caught ends it with 3616.
- ROLLBACK recreated table variables in the user's database, not in temporary
  storage, because SQLite stores their definition without TEMP.

- SET in a trigger or in dynamic SQL lasted until the end of the session. It now
  ends with the module, as it did for procedures.
- An error of CREATE, ALTER or TRUNCATE left the transaction usable in CATCH. It
  now has XACT_STATE() -1. DROP of a missing object, 3726 and 15151 keep it.
- CATCH saw errors of compilation in its own scope. 207, 208, 2705 and the like
  now end the batch, and only a TRY block outside the procedure or dynamic batch
  sees them.

Known differences: 207 has the line of the statement, not of the column;
a failed statement in TRY sends no DONE.

## Names of objects

- Each statement now checks that its name exists and has the right kind before
  it runs, in one place (`object_names.rs`), with the number, state and name form
  of the server: 208, 1088, 2010, 2705, 2714, 2760, 2809, 3701, 3705, 4121,
  4701, 4708, 4902, 8197, 15151 and the cursor errors 16905 to 16950.
- CREATE of a view, module or schema that did not open its batch succeeded, and
  the text after a view or schema ran as a new statement. These now fail with
  111 or 156. Test scripts without GO had to change. An archive that holds such
  a batch from an older version can no longer be replayed.
- CREATE SCHEMA takes its tables, views and permissions into the new schema.
- GRANT, DENY and REVOKE accept SCHEMA, DATABASE, TYPE, USER and ROLE. A schema
  permission covers its objects, and CONTROL includes the other permissions.
- A scalar function in FROM returned one row. The server rejects it with 208.

Known differences: errors of a cursor name have line 1, not 0; CREATE DEFAULT and
CREATE RULE are unsupported.

## Keys, foreign keys and ALTER TABLE

Measured with about 300 typed cases on SQL Server 2022 and 2025.

- ALTER TABLE adds and drops a primary key, also on tables with rows, an identity
  or a computed column. The key is a separate unique index. A dropped key leaves
  the identity counter in place. A new column may declare its own key.
- A table that a foreign key refers to can be rebuilt. The copy keeps every row
  id, and a check at the end rejects a copy that breaks a valid reference.
- ALTER COLUMN lists only the objects that block the change (5074) and then
  reports 4922. Which change an index, CHECK, default or foreign key accepts is
  in `ddl/dependents.rs`. Without NULL or NOT NULL the column accepts NULL
  afterwards. An older version kept the previous setting.
- A foreign key is checked before it is stored: 1753, 1757, 1761 to 1763, 1767 to
  1770, 1773, 1774, 1776, 1778, 1785, 8136, 8139 and 8148. Cascades of DELETE and
  UPDATE are followed separately. Temporary tables ignore foreign keys (1756).
- Error 547 named the first foreign key of the table, or none on the fast path.
  SQLite does not say which key failed. The engine now repeats the write with
  deferred checks, looks for new orphans and undoes it. This costs time only when
  a write fails.
- MERGE checked references after each row, so a valid MERGE on a table that
  refers to itself could fail. It now checks them after the last row.
- Errors that a declaration contains on its own (such as 8110, 1909 or 110) stop
  the whole batch before its first statement, also in a branch that does not run.
- CATCH sees the last error of a statement that reports several. A failed write
  in TRY still reports zero rows to the client.
- Key columns whose size may exceed 900 or 1700 bytes cause warning 1945, and
  fixed-length columns that exceed it cause error 1944.

Known differences: 213 and 207 in a branch that does not run are no error; an
index id that a dropped index had is used again earlier than on the server;
temporary tables cause no 1945.

### Generated constraint names and sp_rename

A constraint without a name gets a name in the form of the server
(`PK__table__` and 16 hexadecimal digits, or `CK__table__col__` and 8), and
`is_system_named` is 1. The digits differ from the server, as they differ between
two servers. They depend on the schema, the table and its id, so a replay of the
archive gives the same names. Constraints of an older database keep their names
(`PK_table`), with `is_system_named` 0.

`sp_rename` renames tables, columns, indexes, constraints, views, modules,
sequences, synonyms and alias types. Earlier versions renamed only tables,
columns and indexes, and failed for a table with a named index. It checks for a
name in use, for dependent expressions and for WITH SCHEMABINDING. The latter
compares names in the text of the module, so a module that only mentions the same
name also blocks the change.

Known differences: `tempdb..sp_rename` cannot rename a temporary table or its
columns; when a row breaks several unique keys, the error can name another key
than the server does.

### Computed columns

An expression that only starts with a parenthesis, such as `AS (a + 1) * 2`, gave
error 102. Computed columns now accept PRIMARY KEY and UNIQUE, and with PERSISTED
also NOT NULL, CHECK and REFERENCES, in the column, in the table and in ALTER
TABLE ADD. CHECK constraints of a table can read them. Errors 1711, 1764 and 8183
reject the other combinations.

A computed column can call GETDATE, NEWID, SUSER_SNAME and other volatile
functions. SQLite only accepts deterministic functions there, so each volatile
function has a second registration with the prefix `generated_`. Persisting such
a column gives 4936 and indexing it 2729. An index on a float column that is not
persisted gives 2799. A user function without SCHEMABINDING counts as
non-deterministic. Known differences: a conversion between text and datetime does
not count as non-deterministic, `COLUMNPROPERTY(..., 'IsDeterministic')` is NULL,
a column with its table name (`t.a`) and OBJECT_NAME are not accepted, and
CRYPT_GEN_RANDOM gives one value for all rows of a statement.

### Stored definitions

`definition` in `sys.computed_columns`, `sys.check_constraints` and
`sys.default_constraints`, and `filter_definition` in `sys.indexes`, have the
normalized text of the server, for example `([a]=(2) OR [a]=(1))` for
`a IN (1, 2)`. Earlier versions showed the SQLite expression for checks and
filters. Databases from those versions keep the old text until the constraint or
index is created again. A function that a definition calls cannot be dropped,
altered, renamed or moved (3729, 15336, 15348). Known differences: a type without
a length shows the default length, `sysname` shows as `nvarchar(128)`, and PARSE
shows as CONVERT.

### Operators and literals

The bitwise operators `&`, `|` and `^` have the precedence of `+` and `-` and
group from the left. Earlier versions bound `&` tighter than `^` and `|`, and all
three looser than `+`, so `1|2&4` gave 1 instead of 0. A unary minus covers a
whole product: `-a * b` is `-(a * b)`. A default accepts arithmetic without
parentheses (`DEFAULT 1 + 2`). A number can end with its point (`1.`). The ODBC
escapes `{d}`, `{t}`, `{ts}`, `{guid}` and `{fn}` are accepted. `{escape '!'}` works after
LIKE. `{fn}` accepts the functions of ODBC and no others: `{fn GETDATE()}` gives
195. Earlier versions did not know LOCATE, INSERT, REPEAT, TRUNCATE, DAYNAME,
MONTHNAME, EXTRACT, TIMESTAMPADD, TIMESTAMPDIFF, CONVERT, DATABASE, BIT_LENGTH
and ATAN2, and `{fn CONCAT(a, NULL)}` gave `a` instead of NULL. Known difference:
an impossible date in an escape gives 242 instead of 241.

### RAND and COMPRESS

RAND gives the numbers of the server for a seed, and for the calls after it:
`RAND(1)` is 0.7135919932129235 and the next `RAND()` is 0.47224141500963573.
The sign of a seed does not count, and 0 or a seed above 2147483562 is the same
as 12345. Earlier versions had another generator. COMPRESS and DECOMPRESS of an
empty value give an empty value, and DECOMPRESS of other data gives 9826. Known
differences: the bytes of COMPRESS, because the data is stored without
compression, and the last digit of some results of COT.

### Indexes in a table declaration

CREATE TABLE, temporary tables, table variables, table types and functions that
return a table accept `INDEX name (...)` among or inside the column definitions.
Earlier versions rejected it with error 156. Known differences:
`fill_factor` is not kept, and UNIQUE constraints get other index ids when the
table also declares indexes.

### Tables of dynamic SQL

A dynamic batch has its own table variables, and its local temporary tables end
with it. A DECLARE that a loop repeats keeps the rows of the table variable.
`sp_executesql` accepts table-valued parameters. Known differences: a write to a
READONLY parameter of `sp_executesql` changes the copy instead of failing with
10700, and a wrong READONLY declaration does not give 346 or 352.

### Rules of table types

A table type keeps its DEFAULT, CHECK, computed column and COLLATE definitions.
Earlier versions dropped them without an error, so a type that an earlier version
created still lacks them: drop it and create it again. Known difference:
`sys.columns` does not list the columns of table types.

### Always Encrypted comparisons

A comparison or IN list with an encrypted column compares the ciphertext that
the client sends. The binary conversions of 22 December 2026 had changed it to
text, so `WHERE ssn = @ssn` found no row.

## LIKE and trailing blanks

`LIKE` and `PATINDEX` ignore the blanks at the end of the value when neither side
is Unicode, so `'U  ' LIKE 'U'` is true for a CHAR(3) column. Earlier versions
returned no row. Blanks of the pattern and of Unicode values stay significant.
A CHECK constraint that an earlier version stored keeps its old comparison.

### Keys with IGNORE_DUP_KEY

Measured on SQL Server 2022 and 2025. An `INSERT` skips every row that repeats a key
with `IGNORE_DUP_KEY = ON`, inserts the others, and ends with message 3604. The skipped
rows are missing from the row count, from `OUTPUT` and from the trigger tables, and they
use up identity values. `UPDATE` and `MERGE` still fail with 2601 or 2627. One
`BEFORE INSERT` trigger for each table implements this, so `CHECK`, `NOT NULL` and
foreign key errors of other rows stay visible. The option works for permanent tables,
temporary tables and table variables, and for `INSERT ... EXEC` and bulk loads.

- `ALTER INDEX ... SET (...)` is accepted. Only `IGNORE_DUP_KEY` has an effect. Errors:
  1979 for the index of a constraint, 1915 and 1916 for a nonunique index, 10618 for a
  filtered index, 2727 for a missing index.
- Difference: when a row repeats two such keys, SQL Server can also skip a later row that
  shares only the second value with the skipped row. PocketTSQL inserts the later row.
- Difference: a bulk load does not send message 3604. The row count is right.
- Difference: with an `AFTER INSERT` trigger, SQL Server names the trigger as the source
  of message 3604.

### Server properties, row counts and STRING_AGG

- `SERVERPROPERTY` and `DATABASEPROPERTYEX` return `sql_variant` with the base type of
  each property. An unknown database gives NULL. The version, the host name, the file
  paths and the update level describe PocketTSQL and differ from a real server. File
  paths, `ProductBuildType` and the update properties are NULL.
- `sys.partitions.rows`, `sys.dm_db_partition_stats.row_count` and `sys.sysindexes`
  count the stored rows, and the rows of the filter for a filtered index. Every read
  counts again, so these views are slow on large tables.
- `STRING_AGG` returns `varchar(8000)`, `nvarchar(4000)` or the `max` type of its input.
  More than 8000 bytes without a `max` input is error 9829.
- `sp_helpindex` uses the texts and the order of the server. A missing table is 15009.

### Updates and deletes that read more than one relation

Measured on SQL Server 2022. An `UPDATE` or `DELETE` with a `FROM` clause, or
with a view, a CTE or a derived table as its target, reads its rows by the rules
of a `SELECT` and then writes the target by row key. Earlier versions treated
every join in the `FROM` clause as an inner join, rejected `APPLY`, took the last
matching row instead of the first, and did not run the triggers of a table that
the statement named by an alias, a view or a CTE.

A join in parentheses, and a join that comes before the `ON` of an outer join
(`a LEFT JOIN b JOIN c ON … ON …`), works in every `FROM` clause. The target of
an `UPDATE` or `DELETE` can be inside it. Measured on SQL Server 2022 and 2025.

`OUTPUT` reads the columns of every joined relation. Differences that remain:

- When a target row matches several source rows, the server takes the first row
  that its plan produces. The order can differ after a `LEFT JOIN` without an
  index on the source.
- `OUTPUT inserted.*` through a view with a computed column fails with 404. The
  server computes the column when it only reads the written row.
- A view with `UNION ALL` reports 4426, not the partitioning error 4440.
- A view with an `INSTEAD OF` trigger that the statement joins gives 414 or 415, like
  on the server. The server finds this error at compile time, so a `TRY` block in the
  same batch cannot catch it there.
- When a CTE or another view leads to a view with an `INSTEAD OF` trigger, the server
  runs the trigger. PocketTSQL gives error 50000 and writes nothing, also for `MERGE`.

### Queries that SQL Server refuses

SQLite accepts these queries and picks a value or an order of its own. They
fail now with the number of SQL Server, measured on 2022.

- A column that is neither grouped nor in an aggregate: 8120 in the select
  list, 8121 in HAVING, 8127 in ORDER BY. A subquery of the select list or of
  HAVING cannot read such a column either. The planner leaves these queries to
  the binder. A constant in GROUP BY is 164.
- ORDER BY: 108 for a position out of range, 408 for a constant, 1008 for a
  variable, 169 for a repeated item, 209 for a name that two result columns
  have, 207 for an alias inside an expression, 145 with DISTINCT, 104 after a
  set operation. Text that is the name of a result column sorts by it.
- A value where a condition is expected is 4145: WHERE, HAVING, ON, IF, WHILE,
  CHECK, CASE WHEN and the operands of AND, OR and NOT. A condition where a
  value is expected is a syntax error.
- Window functions: 4112 without ORDER BY, 10753 without OVER, 10752 with a
  frame, 5366 for a named window, 5308 and 5309 for a constant key.
- Results that are always NULL: 8133 for CASE and IIF, 4127 for COALESCE, 4151
  for NULLIF.

`GROUP BY ... WITH ROLLUP` and `WITH CUBE` work, and so does ORDER BY in a
subquery that reads a column of the outer query.

Differences that remain: `GROUP BY ALL` with a WHERE clause is refused. CREATE
PROCEDURE does not check the grouping; the call does. An aggregate in a
subquery over a column of the outer query does not group the outer query. An
unknown name in ORDER BY after a set operation reports 104 without the 207
before it. A constant function call such as `ABS(1)` in ORDER BY is accepted.
A definition with such a condition that an older archive holds fails to replay.

### Text that becomes a date

Measured on SQL Server 2022: 39 text forms for six types and 40 style numbers for seven numeric
dates, each under `mdy` and `dmy`.

- `CONVERT(date, '05.01.2024', 103)` is 5 January with every separator. Earlier versions read the
  style only with its own separator and returned 1 May. A style that does not fit the text, such as
  103 with `2024-01-05` for `date`, is error 241.
- `datetime` and `smalldatetime` take three digits of a second at most, and an offset only as the
  `Z` of the ISO form. After a `T` the seconds are required, for every type. Earlier versions
  accepted `2024-01-05T10:00:00.1234567` for a `datetime`. The errors are 241 and, for
  `smalldatetime`, 295. This applies to `INSERT`, comparisons, variables, parameters, `ISDATE`,
  `OPENJSON` and the date functions.
- Second 60 is refused. `10 PM` and `13:00PM` are times. `SWITCHOFFSET` and `TODATETIMEOFFSET` keep
  seven digits.

An archive replays SQL text. A statement that an earlier version accepted can now fail there, so
take a full backup after the upgrade.

Known differences: the Hijri styles 130 and 131 are refused for text. `2024-01-05 T10:00:00` is
refused for `datetime2`.

### PIVOT and string function types

Measured on SQL Server 2022. `PIVOT` uses the result type of its aggregate: `SUM` of `smallint` is
`int` and `AVG` of `decimal(9,2)` is `decimal(38,6)`. Earlier versions returned the column type, so
an average lost digits, and refused `COUNT_BIG`, `STDEV` and `VAR`. `STRING_SPLIT` returns the type
and length of its input, with the blanks of a `char` value. `TRANSLATE` returns `varchar(8000)` or
`nvarchar(4000)`. `MERGE` sends no row count under `SET NOCOUNT ON`.

### Writes through views and common table expressions

Measured on SQL Server 2022 and 2025. `INSERT` into a view or CTE writes the table behind it,
through nested views and joins, with the column names of the view in `OUTPUT`. Earlier versions
reported 208. A view with `WITH CHECK OPTION` refuses a row that it would not show, also when
the statement names another view on top of it. This covers `INSERT`, `UPDATE` and `MERGE`.
Earlier versions accepted such rows. A write through a view needs the permission on the first
view, not on the table. Earlier versions did not check it for `UPDATE`, `DELETE` and `MERGE`.

A view keeps its columns in `sys.columns` and `INFORMATION_SCHEMA.COLUMNS` from the time that it
is created. `sp_refreshview` and `sp_refreshsqlmodule` read them again. A view from an earlier
version has no columns there until then. `sp_columns` and `sp_columns_100` return the ODBC types,
lengths and TDS type numbers of the server.

`float(1)` to `float(24)` is `real`. Existing `float(n)` columns keep the type `float`. A
`sysname` column does not take NULL unless the column allows it.

Known differences: `sys.columns` and `sp_columns` show `sysname` as `nvarchar`, and the alias type
of a view column as its base type. `float(54)` and higher is accepted in a column. An
`INSTEAD OF` trigger does not run when a statement reaches its view through a CTE or another view.
Such a statement ends with error 50000 here.

### System-versioned tables

Measured on SQL Server 2022 and 2025. The column catalog keeps the `SYSTEM_TIME` period and
`HIDDEN`, with or without versioning. A star, `inserted.*`, `deleted.*` and an `INSERT` without
a column list leave out a hidden column. This also holds for a derived table or CTE that names
the column, as on the server. `ALTER TABLE` can add and drop the period, change `HIDDEN` and
start versioning on an existing table. New, changed, dropped and renamed columns also change the
history table. Earlier versions accepted these statements without effect and kept no history.

A history table refuses writes, and versioned tables refuse `DROP`, `TRUNCATE` and explicit
period values with the errors of the server. `FOR SYSTEM_TIME` on a view applies to the
versioned tables that it reads.

Known differences: the server checks `ADD PERIOD` and `FOR SYSTEM_TIME` when it compiles the
batch, so it reports a missing column or table before the first statement runs. A `rowversion`
column has the type `binary` in the history table here.

### @@ROWCOUNT

Measured on SQL Server 2022 and 2025. Most statements that do not count rows set
`@@ROWCOUNT` to 0: `SET` options, `PRINT`, `RAISERROR`, transaction statements, DDL, `USE`,
`WAITFOR`, a condition of `IF` or `WHILE`, the ends of `TRY` and `CATCH`, and `RETURN` without
a value. An assignment with `SET` or `DECLARE`, a `RETURN` with a value and a `FETCH` that finds a
row set it to 1. `DECLARE` without a value, `BEGIN ... END` and `GOTO` keep it. Earlier
versions kept the old count everywhere, and stopped a `WHILE` after a million turns.

### MERGE

Measured on SQL Server 2022 and 2025. The target can be a CTE or an updatable view, the
source can be a join in parentheses, `WITH` applies to the whole statement, and `TOP` and
`SET ROWCOUNT` limit the changed rows. Earlier versions ignored `TOP` and the CTEs.
Differences that remain:

- The order of `OUTPUT` rows, and the rows that `TOP` selects, follow the plan of the server.
- `OUTPUT inserted.*` or `deleted.*` for a view or CTE with a computed column gives 404.
- `DELETE` through a view or CTE that joins gives 4405.

### Rows that repeat several unique keys

Measured on SQL Server 2022 and 2025. The server reports the repeated key with the
lowest index id, so a primary key comes before the other keys. An `INSERT` does the
same. Difference: `UPDATE`, `MERGE`, temporary tables and filtered indexes report the
newest index, so the error can be 2601 instead of 2627.

### XML values and types without a comparison

Measured on SQL Server 2022 and 2025. A conversion to `xml` checks that the text is well
formed and stores the canonical form of the server: blanks between elements go, empty
elements become `<a/>`, and entities are resolved. Errors name the line and character.
`xml`, `text`, `ntext` and `image` are refused in comparisons (402), `ORDER BY` (305, 306),
`DISTINCT` (421), index keys (1919, 1977) and most functions (8116). Differences that remain:
`DATALENGTH` of an `xml` value, and the information message 6338.

### Names in ORDER BY

A name in `ORDER BY` means the output column first and the source column second. Earlier
versions sorted `SELECT -A AS A ... ORDER BY A` by the source column.

### Explicit identity values and value counts

An `INSERT` that gives a value for an identity column needs `IDENTITY_INSERT` (544). Earlier
versions accepted such a value for a permanent table when the batch held one statement.
A wrong number of values gives 109, 110 or 213, and `MERGE` or `INSERT ... SELECT` 8101.

### Arguments of functions

Measured on SQL Server 2022 and 2025. The number of arguments is checked first (174, 189,
1076). Numeric functions convert text to `float`, and `CHOOSE` has the type of all its
branches. A date part that a type does not have gives 9810 or 9806 for each row. `DATEADD`
takes `weekday`, and `DATENAME` takes `tzoffset`. `DATE_BUCKET` keeps the type of its input
and counts a `datetimeoffset` at UTC.

`PARSE` and `TRY_PARSE` read numbers and dates in the culture of `USING` or of `SET LANGUAGE`.
Earlier versions ignored the culture, so `PARSE('01/02/2024' AS date USING 'en-GB')` gave
January 2.

`FORMAT` follows the standard and custom format strings of the .NET Framework for numbers,
dates and `time`, in the culture of its third argument or of `SET LANGUAGE`. Earlier versions
ignored the culture, and gave a wrong text for formats such as `d`, `D`, `t`, `G`, `P` and
`E`. A format that .NET refuses gives NULL. For `decimal` and `money` the server copies the
rest of a custom format as plain text after a quoted text; this is reproduced.

The 47 cultures in `crates/pockettsql-types/src/cultures.tsv` hold what SQL Server 2022 and
2025 return. Another culture gives 9818, also where the server knows it. The server accepts
unknown names of a valid form, such as `xx-YY`.

`TOP`, `OFFSET` and `FETCH` need a whole number: another type gives 1060 or 10743, NULL 1014,
a negative value 127 or 10742, and a percentage outside 0 to 100 gives 1031. A `FETCH` of a
variable that is 0 or negative gives 10744, but after the constant `OFFSET 0` it follows the
rules of `TOP`. Differences: the server reports a wrong constant before the first statement
of the batch runs, and also in `CREATE PROCEDURE`; and it does not check a variable when the
query has a constant false condition such as `WHERE 1 = 0`.

### Code pages and collation names

Measured on SQL Server 2022 and 2025. The engine knows the 5508 collations of 2022 and the
5540 of 2025 with their code page, LCID, version, description and TDS bytes. `char`, `varchar`
and `text` values keep only the characters of their code page. Another character becomes a
similar one where the server does so (`ş` is `s` in 1252) and `?` otherwise. A literal without
`N`, a variable and a parameter use code page 1252, a column uses its own, and a result column
goes to the client in the code page of its value. `ASCII`, `CHAR`, `HASHBYTES`, `COMPRESS` and
conversions to `varbinary` read the same bytes. Earlier versions kept every character in the
database, sent all text as 1252, and hashed `varchar` text as UTF-8. Rows that they wrote keep
those characters until the next update.

Two implicit collations in one operation give 468, or 457 where `varchar` values are joined.

Differences that remain:

- The pages 932, 936, 949 and 950 count two bytes for a character, but clients receive `?`, and
  a conversion to `varbinary` gives UTF-8.
- `nvarchar` values with two collations are joined; the server gives 451. `CONCAT` gives 468.
- `UPPER` and `LOWER` of a UTF-8 value keep the declared length; the server makes it longer.
- `CHECKSUM` and `BINARY_CHECKSUM` have other values than on the server.

### FOR JSON AUTO and FOR XML AUTO

Measured on SQL Server 2022 and 2025. The tables of a join nest in the order of their first column,
also with `SELECT *` and columns without a qualifier. Consecutive rows with the same values share an
object. An expression belongs to the column before it. A table without an alias has the name that
FROM gives it, so `dbo.Orders` stays `dbo.Orders`. `OPENJSON` and `STRING_SPLIT` are no tables.
Earlier versions gave flat rows for JSON.

### PIVOT and UNPIVOT over a join

`a JOIN b ON ... PIVOT (...)` pivots the whole join (156 in earlier versions). `UNPIVOT` has the
value before the name in `SELECT *`.

### Databases with another collation

Measured on SQL Server 2022 and 2025. `CREATE DATABASE` and `ALTER DATABASE ... COLLATE` set the
collation of new columns, literals, variables, parameters and function results. Earlier versions
accepted the clause and ignored it. The server keeps `SQL_Latin1_General_CP1_CI_AS`, also in
tempdb, so a `#temp` column compared with a column of a Turkish database gives 468 unless it has
`COLLATE DATABASE_DEFAULT`. A table variable has the collation of the database. Column and table
names follow the collation too: in a Turkish database `ID` is not `id` (207, 208). A backup and a
replica carry the collation.

Names with other letters than ASCII ignore the case, so `ünvan` finds the column `Ünvan`. Earlier
versions gave 207 or 208.

`USE` in `EXEC (...)` and `sp_executesql` ends with that batch. `EXEC other.dbo.proc` and
`EXEC other..sp_executesql` run in the other database, and `EXEC @name` takes the name from a
variable. The text of `EXEC (...)` is Unicode.

Differences that remain:

- A batch or procedure of another database cannot run inside a transaction or `INSERT ... EXEC`
  (50000), because a session holds one database for the whole transaction.
- System procedures other than `sp_executesql` ignore the database in their name.
- Two names that differ only in case cannot exist together in a case-sensitive database.
- `ALTER DATABASE ... COLLATE` does not check for objects that depend on the collation (5075, 5072).
- Statements in these databases do not use the compiled fast path.

### Cursors

Measured on SQL Server 2022 and 2025. A cursor follows its tables:

- A default, `FORWARD_ONLY` or `DYNAMIC` cursor reads the present rows. It skips a deleted row and
  finds changed and new rows after its position. `@@CURSOR_ROWS` is -1.
- `KEYSET`, `SCROLL` without a kind, and a cursor with `TOP`, `OFFSET`, a subquery in the select
  list or an order without an index keep the rows of `OPEN` and read their present values. A
  deleted row gives `@@FETCH_STATUS` -2. Without a unique key the cursor is static.
- `STATIC`, `DISTINCT`, grouping, windows and `UNION` keep the rows and values of `OPEN`.
- `FETCH` without `INTO` adds the hidden column `ROWSTAT`, which is 1, or 2 for a deleted row. After
  the last row it sends the columns without a row. The tables and keys of the columns, which the
  server also names for the client, are not sent.
- A failed `FETCH` sets `@@FETCH_STATUS` to -1.
- A local cursor is not visible in a procedure, a trigger, `EXEC('...')` or `sp_executesql`, and ends
  with the code that declares it. `sp_executesql` takes `@c CURSOR` and `@c CURSOR OUTPUT` (16951).
- The values of variables are the ones at `DECLARE`.
- A cursor is forward-only unless it is `SCROLL`, `STATIC`, `KEYSET` or `DYNAMIC` (16911, 16925).
- `UPDATE` and `DELETE` accept `WHERE CURRENT OF` (16917, 16929, 16931, 16932, 16933, 16947).

Known differences: a cursor over a view, a common table expression or a derived table is static and
read-only here, and dynamic on the server. A `FAST_FORWARD` cursor with `DISTINCT` is static here.
When the current row is deleted, a new
row with a lower key in the same step is read next. A dynamic cursor over more than 100 rows
notices a passed row that an `UPDATE` moves ahead only when a new row arrives. Rows of a heap come
in the order of their insertion, not of the free space in its pages.

### The order of text

Measured on SQL Server 2022 and 2025. `sort_orders.tsv` has the order of every character of the
Basic Multilingual Plane in the three generations of Windows collations, the letters that each
language moves, letter pairs such as the Czech `ch`, and the `varchar` order of the SQL collations.
A comparison looks at the letters first, then at accents, case, kana and width, and then at hyphens
and apostrophes. In 670 lists of random words, two for each option of each collation, 661 had the
order of the server. Earlier versions sorted other letters than A to Z by code point, so `ç` came
after `z`, and case-sensitive collations put `B` before `a`. The first start with an older database
builds its indexes again.

Known differences:

- In SQL collations, `nvarchar` columns do not treat `ß` as `ss` or `æ` as `ae` in `=`, `GROUP BY`
  and `DISTINCT`. They do in Windows collations, and in every order.
- `LIKE`, `CHARINDEX` and `REPLACE` compare one character with one character, so `ß` does not
  contain `ss`.
- East Asian collations sort ideographs like Latin1. Characters outside the plane come last.
- `Hungarian_Technical` differs for some accents.
- Names of objects follow case and the Turkish letters only.

### Row GUID and sparse columns, checksums

Measured on SQL Server 2022. `ROWGUIDCOL` and `SPARSE` are properties of a column in `CREATE TABLE`,
`ALTER TABLE` and `sys.columns`. A sparse column is stored like any other. `$IDENTITY`, `IDENTITYCOL`,
`$ROWGUID` and `ROWGUIDCOL` read the column of a table. `CHECKSUM` and `BINARY_CHECKSUM` have the values
of the server.

Known differences:

- `$ROWGUID` does not see through a view, a CTE or a derived table. `$IDENTITY` also works on a derived
  table, where the server gives error 207. `INSERT` and `SET` do not take these names (102).
- `[$IDENTITY]` in brackets also means the identity column.
- `COLUMN_SET` and `FILESTREAM` are not supported (102). `sys.columns` has no rows for table types.
- `CHECKSUM` of `nvarchar`, `decimal`, `sql_variant` and of `varchar` in another collation than
  `SQL_Latin1_General_CP1_CI_AS` has another value than the server. Equal values have equal sums.

### Partitioned tables

Measured on SQL Server 2022. Partition functions and schemes, tables and indexes on a scheme,
`$PARTITION`, `SWITCH`, `SPLIT`, `MERGE`, `TRUNCATE ... WITH (PARTITIONS (...))` and `REBUILD PARTITION`
work, and the catalog views show each partition with its rows. The rows stay in one SQLite table, so a
partition does not make a query or `SWITCH` faster.

Known differences:

- The name of a filegroup that does not exist is accepted.
- `sys.partition_range_values.value` has the type of the boundary and not `sql_variant`.
- `SWITCH` reads the rows to see that they fit in the target. The server wants a CHECK constraint that
  proves it.
- `$PARTITION` with a database name does not work, and temporary tables ignore the scheme.

### Permissions on columns and modules

Measured on SQL Server 2022. A statement needs the permission of every table, view, function and column
that it reads, also in subqueries and in the `WHERE` of `UPDATE` and `DELETE`. `GRANT`, `DENY` and `REVOKE`
take columns. Errors 229 and 230 end only their statement.

Known differences: `HAS_PERMS_BY_NAME` ignores permissions on columns, `GRANT` on an object of the
schema `sys` gives 15151, and `CREATE DATABASE` needs no permission (262).

### Schema binding and indexed views

Measured on SQL Server 2022. A module `WITH SCHEMABINDING` keeps the tables, columns and modules that it
reads from being dropped, altered or renamed. A schema-bound view takes a unique clustered index and then
other indexes, with the rules of the server for its definition. Each write checks that the keys of these
indexes stay unique. A view with an index is still computed when a query reads it.

Known differences:

- When the definition does not prove that the keys are unique, each write to its tables reads the whole
  view.
- A module that an earlier version created binds nothing until `ALTER` stores it again.
- The rows that a cascade of a foreign key changes are not checked.
- `NOEXPAND` on a view without an index is ignored (8171).

### Dates, languages and computed text

Compared with SQL Server 2022 CU28.

- A stored date has one text form. Date functions, casts and computed columns read it
  without the date order of the session. Before this change a session with
  `SET DATEFORMAT dmy`, or with a language such as `British`, swapped day and month of a
  `datetime` column in `MONTH`, `DATEADD`, `DATEDIFF`, `DATENAME`, `CAST` and in assignments.
  Only character values follow the session. In `CASE`, `COALESCE`, `IIF` and `CHOOSE` each
  character branch is converted on its own.
- `DATEPART(week)` and `DATENAME(week)` count weeks from the day of `SET DATEFIRST`.
- `SET LANGUAGE` knows the 34 languages of the server. The language decides the names of months
  and days in `DATENAME`, in `CONVERT` to text and in text that is read as a date, and it sets
  `@@LANGID`. `sys.syslanguages` and `sp_helplanguage` have the rows of the server.
- Text from `VALUES`, `STRING_SPLIT`, `OPENJSON`, `APPLY`, `nodes()`, `+`, `CONCAT`, `ISNULL`,
  `CASE` and other expressions is sorted, grouped and compared by its collation. It was compared
  byte by byte. The `key` column of `OPENJSON` has the collation `Latin1_General_BIN2`.
- `UPPER` and `LOWER` change one letter to one letter with the tables of the server for
  collations of version 80, 100 and 140.

Known differences: error and information messages stay in English in every language, also 5703.
Which one of several equal values `DISTINCT`, `GROUP BY`, `MIN` and `MAX` return can differ, the
server does not define it.

### Errors before a batch runs

Measured on SQL Server 2022. The server binds every statement of a batch whose tables exist before it
runs the first one, also in a branch that does not run and inside `TRY`. A wrong column, a wrong number
of columns, a type clash or a misplaced aggregate then stops the whole batch. The same holds for the
text of `EXEC('...')` and `sp_executesql`, for `CREATE PROCEDURE`, `CREATE FUNCTION` and
`CREATE TRIGGER`, and for a procedure whose tables changed since its creation. Earlier versions ran the
statements before the wrong one and kept their changes. A statement on a table that does not exist yet
still waits until it runs, so the statements before it take effect.

`ALTER TABLE t ADD c INT; SELECT c FROM t` in one batch therefore gives 207 and does not change the
table, as on the server.

A call of a function has to name every parameter (313, 8144), and `DEFAULT` uses the declared value.
Earlier versions gave NULL to a table function for `DEFAULT`. A table function without parentheses gives 216.

Known differences: these statements report their errors only when they run:

- a statement that uses a table variable, an `OUTPUT` clause of `MERGE`, `inserted` or `deleted`, a catalog view, or a table of another database;
- statements after `USE`.

A statement with several wrong names reports the first one only.

`WHEN NOT MATCHED` of `MERGE` sees only the columns of the source, and `BY SOURCE` only those of the
target. Earlier versions gave 209 for a column name that both have.

### Types that do not mix

Measured on SQL Server 2022 for 34 types on both sides of 19 operations: comparisons, `IN`, `BETWEEN`,
`NULLIF`, arithmetic, bitwise operators, `CASE`, `COALESCE`, `ISNULL`, `UNION`, `INSERT`, `UPDATE`, variables
and `CAST`. The result is `crates/pockettsql-types/src/type_pairs.tsv`, and `type_pair::check` is the only place that
decides. Earlier versions accepted pairs such as `int = date`, `bit + bit` or `int = uniqueidentifier`.

- A number beside a `datetime` or `smalldatetime` in `CASE`, `COALESCE`, `IIF`, `UNION` or `VALUES` becomes a date.
  Earlier versions kept the number type, which gave a wrong value or 245.
- A scalar function converts its arguments, its variables and its result to the declared types. Earlier
  versions skipped this for a function with a single `RETURN`: `dbo.f('abcdef')` with `@a varchar(3)` saw all six
  letters. An argument such as `NEWID()` or a subquery now runs once.
- Unary minus and `~`, `DATEADD`, `STDEV`, `VAR`, `CHECKSUM_AGG` and the mathematical functions refuse the types that the server refuses.
- `CHECKSUM_AGG` without rows gives NULL.

Known differences: 260, which names the table and the column, is 257 here outside `INSERT` and `UPDATE`; an integer literal
in `column = 1` is called `int` instead of `tinyint` in the message; `MAX` of a `rowversion` is `varbinary`; error 2739 for a
`text` variable is missing.

### Row sources with columns that nothing reads

Earlier versions gave 50000 ("Wrong number of parameters") for a query on `CROSS APPLY`, `OUTER APPLY` or
`OPENJSON … WITH` that did not read the last columns of the row source, such as `SELECT COUNT(*)`.

With `IDENTITY_INSERT` on, an `INSERT` or `MERGE` without a value for the identity column gives 545, as on the server.

### Variance over a window and module texts

`STDEV`, `STDEVP`, `VAR`, `VARP` and `CHECKSUM_AGG` accept `OVER`. The variance uses the sums of the values and of their squares,
which gives the same last digits as the server. `sys.sql_modules` keeps `CREATE` for a module that `ALTER` or `CREATE OR ALTER` wrote.

### Message texts, default arguments and @@IDENTITY

Measured on SQL Server 2022.

- `RAISERROR` and `FORMATMESSAGE` format like `printf`: flags, width, precision, `*`, `%x`, `%o`, `%u` and
  `%I64d`. A value of another type gives 2786, an unknown specification 2787, and a type such as `bit` or
  `datetime` 2748 before the batch runs. A missing value prints `(null)`. A message has at most 2047
  characters and then ends with `...`. `THROW` loses its whole text when a `%` escapes nothing.
- `EXEC p DEFAULT` and a client parameter without a value (`SqlParameter.Value = null`) use the default of
  the declaration. Earlier versions passed NULL for such a parameter.
- An `INSERT` into a table without an identity column sets `@@IDENTITY` to NULL, but not inside a trigger.

Known differences: `sp_executesql` accepts `DEFAULT` for its declarations (214), system procedures do not
count their arguments (8144), `@@ERROR` is 2786 instead of 50000 after a `RAISERROR` with a severity over 10
that cannot be formatted, and the messages of the server below 50000 have no text.

### Recursive CTEs, .WRITE and ISNUMERIC

Measured on SQL Server 2022. A recursive CTE stops with error 530 after 100 steps, also in a view, an
inline function, an INSERT, UPDATE, DELETE or MERGE, unless `OPTION (MAXRECURSION n)` gives another
limit. Earlier versions had no limit without the hint and ignored the hint of an UPDATE, DELETE or
MERGE. A CTE can have several recursive members. `SET column.WRITE(...)` works on `varbinary(max)`.
Earlier versions set the column to NULL when the offset was the length of the value. `ISNUMERIC` takes
signs, points, commas and currency symbols like the server.

Known differences:

- A recursive member that reads the CTE in a derived table fails with 50000.
- `GROUP BY ALL` with a WHERE clause is refused (102).
- An integer literal in a set operation beside a decimal counts ten digits: `SELECT d UNION ALL SELECT 0`
  gives `decimal(13,3)` for a `decimal(10,3)`, not `decimal(10,3)`. `COALESCE`, `IIF`, `CASE`,
  `CHOOSE`, `GREATEST`, `LEAST` and `VALUES` count the digits of the literal.
- Full-width characters differ from the plain ones (`N'ａ' <> N'a'`) in the `SQL_` collations. SQL Server
  compares nvarchar by the Windows rules there.
- `CREATE RULE`, numbered procedures (`p;2`), `READTEXT`, `UPDATETEXT`, `WRITETEXT` and `COLUMN_SET` are refused.

### Columnstore and XML indexes, DROP_EXISTING

Measured on SQL Server 2022. `CREATE COLUMNSTORE INDEX`, clustered or not, and primary and secondary XML
indexes are entries of the catalog with the rules and errors of the server. Queries give the same rows
with and without them. `DROP_EXISTING = ON` replaces an index and keeps its id, and `DROP INDEX` takes
several indexes and the old form `table.index`. Earlier versions gave 102 for a columnstore index and
ignored XML indexes without a word.

Known differences:

- `sys.column_store_row_groups` and the other views of the storage are missing (208).
- A cursor over a table with a clustered columnstore index works here (35370 on the server).
- `CREATE TABLE` and `ALTER TABLE ... ADD` number the nonclustered indexes of one statement in
  the order in which it declares them, SQL Server in the reverse order. Only `index_id` differs.
- `tempdb.sys.indexes` does not list the indexes of local temporary tables.
- `ORDER (...)` of a columnstore index, compression and other storage options are read and not kept.

## Description of a batch without running it

Measured on SQL Server 2022. `sp_describe_first_result_set` and the functions
`sys.dm_exec_describe_first_result_set` and
`sys.dm_exec_describe_first_result_set_for_object` share one implementation.
It follows `IF`, `TRY`, `WHILE`, `EXEC` of a procedure or of a literal text,
`OUTPUT` and table variables. The functions return an error as rows.

Known differences:

- The arguments of the functions must not name columns of another relation in
  `APPLY` (error 4104).
- The result set of a system procedure is refused with error 50000.
- Messages 11509, 11513, 11521 and 11525 show the whole batch and not the one
  statement.
- The columns of alias types, `sysname` included, have no `user_type_*` values.
  Columns of catalog views have no source and count as not updateable.

## Text and comments without an end

A text, a name in brackets or a name in quotation marks without its end gives
error 105, and error 102 as well where a value was expected. A comment without
its end gives error 113. Syntax errors earlier in the batch come before them.

## After a syntax error

Measured with about 400 batches on SQL Server 2022. The server does not stop at
the first syntax error, and neither does the parser here.

- It goes on at the next word that begins a statement, or at a semicolon. The word
  with the error can be that word: `SELECT 1 + SELECT 2 +` has two errors.
- A further 102 or 156 comes only after three accepted tokens. `SELECT 1) SELECT 2)`
  has one error, and `SELECT 1) SELECT 2, 3)` has two. Other errors always come.
- An undeclared variable and an unknown function also end their statement.
- A block stays open after an error in it, unless the error is its first word.
  Then its END has no BEGIN and gives another error.
- The rest of the batch does not open it. A module there gives 111, and a scalar
  function 178 as well. An error at the first word of the module body hides 111.
- A failed DECLARE declares nothing, so later uses of its names give 137.
- A name that opens a batch is the name of a procedure: `foo bar baz` gives 102
  near `baz`. `#` alone is a name too.

CAST to `decimal(50)` is `decimal(38)`, and to `float(60)` is `float`. A variable
or a column with these types gives 2750, and `decimal(50, 1)` gives 2717 for a
variable and in CAST.

Known differences: a date part that does not exist is found after the text is
parsed, so its error 155 does not come beside syntax errors; `EXEC p @a 1` with an
undeclared `@a` gives 137 and not 102; an unknown table hint gives 208 and not 321;
`CATCH` is not a name; `BREAK` after an error in a WHILE without a block gives 135.

## Functions inside queries, and stars of outer tables

Measured on SQL Server 2022.

- The body of an inline table function, a scalar function or a security predicate can
  read a table with the same name or alias as a table of its caller. Each argument
  still belongs to the caller: `FROM t CROSS APPLY f(t.a)`.
- `x.*` in a subquery can name a table of a query around it, as in
  `CROSS APPLY (SELECT x.*)` and `(SELECT x.* FOR JSON PATH)`. The nearest query with
  that name counts. A name that no table
  has gives 107, after 208 for a table that does not exist.
- A scalar function whose body has a query can stand in an aggregate, in GROUP BY and
  in a default, a CHECK or a computed column, where a query itself cannot.
- OUTPUT takes only functions WITH SCHEMABINDING that read no table (345).
- A CTE that reads its own name needs a top-level UNION ALL (252) and a first member
  that does not read it (246).
- A date part that does not exist (155) or is no word (1023) is an error of the text,
  also in a branch that does not run and in the body of a new module.
- The CHECK of one column reads no other column (8141), also in a table variable, a
  temporary table and a table type.
- The names of a row and of ROOT in FOR XML have to be XML names (6850, 6846, 6861).

Known differences: several names that do not resolve in nested queries of one statement
give one error instead of one for each; an unqualified column inside a subquery that is
itself the argument of an inline function can bind to a table of the body; `deleted.rn`
of a CTE with ROW_NUMBER shows the number before the DELETE. An error of a module that
is used more than once in a statement is shown once.

`varbinary` values that differ only in zeros at the end (`0x41` and `0x4100`) are equal
everywhere: in comparisons, joins, GROUP BY, DISTINCT, UNION, INTERSECT, EXCEPT, RANK, and
in PRIMARY KEY, UNIQUE and unique indexes (2627, 2601, 1505). One exception is a FOREIGN KEY:
SQLite compares the bytes of the two columns. After `INSERT u VALUES(0x01)`, SQL Server
accepts `0x0100` in a column that refers to `u`, and PocketTSQL returns 547. The spelling
that a group of equal values shows (`0x01` or `0x0100`), and the one that error 1505 names,
depends on the order in which the rows are read.

## Cancellation of single statements

A batch of one SELECT, INSERT, UPDATE or DELETE can run on the thread of its connection,
which does not read the attention of the client in that time. Such a statement stops
after 50 ms and starts again on the general path, where a command timeout or a cancel
ends it, undoes its changes and leaves the connection open. Writes that go through the
group commit of a database on disk do not have this limit.

## Table hints, row size and names of functions

Measured on SQL Server 2022.

- The hints in `WITH (...)` have to be known (321) and may not contradict each other
  (1047). A target of a write takes no NOLOCK (1065), FORCESEEK (10724) or FORCESCAN
  (10745), and INSERT also no READPAST (4102) or READCOMMITTEDLOCK (4140). In FROM
  they are allowed. Only a single hint can stand without WITH, and not at a target.
- A table whose smallest row has more than 8060 bytes gives 1701.
- A built-in function has no brackets around its name, and only a function with a
  schema takes DEFAULT.
- A filtered index compares columns with constants, joined by AND. BETWEEN, OR, LIKE
  and NOT are errors, and any other comparison gives 10735.

Known differences: an index that a hint names need not exist (307, 308); an index entry above 900
or 1700 bytes is stored and does not give 1946. `SNAPSHOT` (367), `NOEXPAND` on tables or unindexed
views (8171/2), `IGNORE_TRIGGERS` (8171/1), `READPAST` beside incompatible isolation hints (650),
and `ALTER COLUMN` / `SELECT INTO` row size limits (1701) now match SQL Server 2022.

`CATCH` sees the first error of a batch that does not compile, and the last
error of a statement that fails while it runs. `@@ERROR` has the last one. A
failed `sp_describe_first_result_set` ends the batch on the server, and here
the next statement runs.

## Tables inside functions

Measured on SQL Server 2022. A function runs in one of two places: before the
query when its arguments are constant, or inside the query for each row of
`APPLY`. In both places its table variables apply IDENTITY, DEFAULT, computed
columns, NOT NULL, CHECK, PRIMARY KEY, UNIQUE, IGNORE_DUP_KEY and the length of
text, and `OUTPUT ... INTO` writes its rows. The first error ends the statement
that calls the function.

Known differences:

- `MERGE` on a table variable of a function is refused with error 443.
- When a function with constant arguments fails, its error comes without the
  empty result set that the server sends first.
- The hexadecimal name of a table variable in a message has other digits.
  (Named constraints in `RETURNS @r TABLE` now give 156 as on the server.)

## Names, numbers and texts of objects

Measured on SQL Server 2022.

`OBJECT_ID` finds every kind of object: tables, views, modules, triggers,
constraints, sequences and synonyms, also in another database. The type
argument ignores case and trailing spaces. `OBJECT_NAME` and
`OBJECT_SCHEMA_NAME` give NULL for a database that is not the current one,
unless it is written as `DB_ID('name')`. `OBJECTPROPERTY` gives 0 or 1 where the
property applies to the kind of object, and NULL elsewhere.

Every object has its own number. Foreign keys, primary keys, unique keys and
defaults could share a number with another object before. An existing database
gets new numbers for its foreign keys when it is opened, so a stored
`object_id` of a constraint is no longer valid.

`sys.sql_expression_dependencies` and `sys.dm_sql_referencing_entities` read the
statements of a module, not its text. Names in strings, comments and dynamic
SQL are not dependencies.

`DBCC CHECKIDENT` reports the values and sets the counter as the server does:
`RESEED` on a table that never had a row gives the next row exactly that value,
and a value below the current maximum is accepted.

`CONTAINS` and `FREETEXT` on a table without a full-text index give error 7601.

Known differences:

- System objects such as `sys.objects` and `sp_help` have no object number.
  (`OBJECTPROPERTYEX` now returns `sql_variant`, resolves synonym `BaseType`,
  and computes `IsDeterministic` for `WITH SCHEMABINDING` modules.)
- `IDENT_CURRENT` and `CHECKIDENT` show another value between `RESEED` on an
  unused table and its first row.
- `sys.dm_sql_referenced_entities`, `sys.dm_db_stats_histogram`,
  `sys.dm_db_index_operational_stats`, `sys.dm_db_database_page_allocations`,
  `sys.dm_io_virtual_file_stats`, `sys.dm_os_volume_stats` and `fn_dblog` are not
  offered (208).
- `sys.dm_exec_query_plan` is always empty. `sys.dm_db_stats_properties` has NULL
  for `steps` and `modification_counter`.
- `sys.dm_exec_sql_text` knows only the running batch and modules. A nested
  `EXEC('...')` shows the outer text.
- A `database..name` dependency shows the schema dbo, and the server shows it
  empty.
- `sp_depends` returns no rows and no message.
- `CREATE TABLE database.schema.name` inside `EXEC('...')` is refused (50000).
- `tempdb.INFORMATION_SCHEMA.COLUMNS` does not list local temporary tables, and
  their `create_date` is the time of the query.

## Sessions, requests and waits

Measured on SQL Server 2022 with an owner of a lock, two sessions that wait for
it and a fourth that looks at them. `sys.dm_exec_requests`,
`sys.dm_exec_sessions`, `sys.dm_exec_connections`, `sys.sysprocesses`,
`sys.dm_os_waiting_tasks`, `sys.dm_tran_locks`, `sp_who` and `sp_who2` show every
session of the server. A waiting request has the status `suspended`, the type
and resource of its wait, and the session that blocks it.
`sys.dm_exec_sql_text` and `sys.dm_exec_input_buffer` show the text of other
sessions. A login outside sysadmin sees other sessions only when granted
`VIEW SERVER STATE` (or `CONTROL SERVER`), and otherwise sees only its own
session.

Reading `sys.dm_tran_locks` after `ALTER TABLE` in the same transaction waited
for that transaction until the client gave up. The view no longer reads storage.

Known differences:

- Waits on the single writer of SQLite are not shown as lock waits.
- The server queues requests, so a third session can be blocked by the second.
  Here every waiting session names an owner of the lock.
- Tables have the modes IS, IX, S, SIX, X, Sch-S and Sch-M, and keys S, U and X.
  There are no page, metadata and database locks. A lock on all rows or on the
  space between them shows as one key, and not with a key range mode.
- The text of a simple statement is what the client sent, not the parameterized
  form. Statement offsets are 0 and -1.
- `open_transaction_count` does not count the transaction of an autocommit
  statement.
- A request that runs in the compiled fast path without waiting does not change
  `last_request_start_time`.
- System sessions are not listed.

## Lock hints and READPAST

Measured on SQL Server 2022: 56 statements that hold locks, and 20 statements of
a second session against each of them. 467 of the 1120 results differed. With
`--data-dir` 43 are left, and each one belongs to a difference below.

- `TABLOCK` and `TABLOCKX` took no lock. Hints in a CTE, a derived table, a
  subquery, `IF`, `SET`, `SELECT @x =`, a cursor and a source of `INSERT` took
  none either.
- `UPDLOCK` with an alias, a join or `TOP` locked the whole table. A statement now
  locks the rows that it reads or writes.
- `READPAST` did not skip rows. Two workers could take the same job from a queue,
  or wait for each other. `SELECT TOP (1) ... WITH (UPDLOCK, READPAST)`, an
  `UPDATE` through a CTE, `UPDATE TOP (1)` and `DELETE TOP (1)` now give each job to
  one worker. `lock_hints_test.rs` runs four workers on each of them.
- An `INSERT` locked the table. It now stops only a scan and a locked range.
- With `--data-dir`, a second writer waited up to 75 seconds for the first one. It
  ignored `SET LOCK_TIMEOUT`, and a cancellation closed the connection. It now
  ends with error 1222 or with the cancellation.

A scan locks or waits for every row, and `SERIALIZABLE` and `HOLDLOCK` also lock the
space for new rows. The query plan of SQLite decides whether a statement scans.
An `UPDATE`, `DELETE` or `MERGE` of more than 5000 rows locks the table if no other
session is in the way.

Known differences:

- SQLite has one writer for each file. Until the first writer ends, a second one
  waits even for other rows and other tables. Without a lock timeout it gets error
  1222 after 30 seconds.
- `NOLOCK` reads the last committed rows, not the changes of other transactions.
- A locked range covers all space for new rows, not only the space next to its
  keys. The row after the range is not locked.
- `READPAST` also skips rows that `PAGLOCK` has locked.
- `NOWAIT` does not see an `UPDATE` that changed no row.
- A hint on a view has no effect on its tables, and hints inside a view or a
  function are ignored. A table of another database takes no locks.
- A query that needs a row of an outer query locks every row if it has a locking
  hint, and does not wait otherwise.

## First writes of a transaction

The first writes of a transaction can stay in memory until something needs them.
Until then other sessions can write. Measured on SQL Server 2022, except where
the text names a wait for the writer of SQLite.

- `DECLARE @v int = (SELECT ...)`, and `SET @v = dbo.f()` with a function that
  reads a table, returned the values from before an earlier `UPDATE` of the same
  transaction. Expressions that read a table now see all writes before them.
- `EXEC`, dynamic SQL, a cursor or a write to a table variable in a transaction
  took the only writer of the file, also if nothing was written. Every other
  writer had to wait for the commit. Now only a write to a table takes it.
- A transaction that had read data could not write after
  another session committed, and got error 1222. It happened after
  `INSERT #t SELECT ...` and with `REPEATABLE READ` and `SERIALIZABLE`. The
  transaction now begins again as the writer and keeps its temporary tables and
  savepoints. The
  rows that it depends on are locked, so nothing that it read can differ.
- A write outside a transaction waited up to 30 seconds for another writer,
  whatever `SET LOCK_TIMEOUT` was. The thread that groups commits now gives such a
  write back to its session, which waits with its own limit.
- A table variable with a computed column lost its rows on `ROLLBACK`.
- `CREATE TABLE #t`, `SELECT ... INTO #t` and changes of a temporary table took the
  writer, too. They no longer do.

Known differences:

- A transaction with a trigger or an uncommitted schema change cannot begin again. It
  gets error 1222 if it read before another session committed.

## Sessions that write at the same time

Measured with 12 connections that run 720 transactions: transfers between 20
accounts in a procedure with `UPDLOCK`, the same with `REPEATABLE READ`, and
workers that take jobs from a queue with `READPAST` through a temporary table. SQL
Server 2022 took 1 to 10 seconds and chose 0 to 3 deadlock victims.

Neither storage mode could finish this load. A session that had the writer of the file
waited for a row, and the session with that row waited for the writer. The lock
manager did not see the second wait, so both stopped until a timeout. No data was
wrong. Now the load ends in a similar time with 0 or 1 victims.

- The writer is a lock, so a deadlock with it is found at once. No view shows it.
- A transaction that has not written yet lets the others go first and waits
  again. A statement outside of a transaction runs again. The client sees no error.
- When other sessions hold locks, a transaction that is going to write first waits
  for its turn. After a second without progress of the others it goes on.
- `REPEATABLE READ` and `SERIALIZABLE` lock rows and no longer open a storage
  transaction, except to read a view.

Known differences:

- Two transactions that have both locked rows can still deadlock where SQL Server
  only waits, because one of them needs the writer. One gets error 1205.
- A transaction that writes while an independent one stays open can take a
  second longer.

Tests that share one database and roll back at the end were measured as well: 12
connections, 144 tests with Dapper, cascades, a trigger, a procedure, `MERGE`,
temporary tables and `TransactionScope`. All of them pass in both storage modes and
the database keeps its rows. SQL Server 2022 chose 23 deadlock victims in each of two
runs. A test that holds its transaction open makes the other writers wait, so with
200 ms in each test the run took 26 to 27 seconds, and 18 seconds on SQL Server.

## Databases in memory

`--memory` used the shared cache of SQLite, which locks each table that a
transaction reads until the transaction ends. An open `SNAPSHOT` transaction stopped
all writers until their command timeout, and an uncommitted `CREATE TABLE` stopped
every other session of the database. `--data-dir` had neither problem.

The databases are now files that exist only in the memory of the process and use the
write-ahead log, the same as `--data-dir`. Nothing is written to disk. Both storage
modes have the same known differences in the lock measurements above: 23 of 680 and 20
of 440 steps, where `--memory` had 41 and 36.

Measured on SQL Server 2022 and in both modes with 8 parallel workers: `SqlBulkCopy`, table
parameters, MARS, `sp_getapplock`, `SNAPSHOT` with error 3960, a job queue with
`READPAST`, cancellation and command timeouts. All 56 tests pass. With the shared cache
42 to 45 of them passed.

Known differences:

- Each new connection reads the catalog once, which takes a few milliseconds. A test
  suite that creates a database for each test needs 1.9 instead of 1.3 seconds for 8
  databases. SQL Server needs 3.8 seconds.


## Temporary objects and their owner

Measured on SQL Server 2022 with a user that has no permissions.

- Such a user can create, change and drop temporary tables and procedures. `CREATE
  INDEX`, `ALTER TABLE`, `DROP INDEX` and `TRUNCATE TABLE` on `#t`, every statement on
  `##t` and `CREATE PROCEDURE #p` asked for permissions in the database.
- `ALTER INDEX ... REBUILD` or `REORGANIZE` and `CREATE`, `UPDATE` and `DROP STATISTICS`
  work on temporary tables.
- Missing targets have the numbers of the server: 2727 for an index, 1088 for the table
  of `ALTER INDEX` and `CREATE STATISTICS`, 2706 for `UPDATE STATISTICS`, 3701 for `DROP
  STATISTICS`. Existing statistics give 1927. `CREATE STATISTICS` accepted a column that
  does not exist, and now gives 1911.

Known differences:

- `ALTER INDEX ... DISABLE` on a clustered index of a temporary table is refused.
  Non-clustered `DISABLE`, `REBUILD`, `SET (IGNORE_DUP_KEY = ...)`, and
  transactional `CREATE`/`DROP STATISTICS` rollback all work on temporary tables.

## Objects of another database

Measured on SQL Server 2022 with the same names in both databases.

- `other.dbo.v`, `other.dbo.f(1)`, `other.dbo.tvf(1)` and a synonym for one of them used
  the view or function with the same name in the current database. Reads returned the
  wrong rows, and writes through such a view changed the wrong table. The database in the
  name now decides, also for every name inside of the view or function.
- A common table expression of a query replaced a table with the same name inside of a
  view or inline function that the query used.
- Triggers of a table in another database did not run. A statement that changes another
  database now runs there: triggers, `MERGE`, `SELECT INTO`, `OUTPUT INTO`, `CREATE`,
  `ALTER`, `TRUNCATE` and `DROP TABLE`, indexes and statistics.
- `FOR SYSTEM_TIME` works on a table of another database.

Known differences:

- Inside of a transaction, with `IMPLICIT_TRANSACTIONS` or after `EXECUTE AS`, plain
  `INSERT`, `UPDATE` and `DELETE` work. A statement that fires triggers in the other
  database fails with error 50000, and so do `MERGE`, `SELECT INTO` and DDL there.
- Functions of another database work when they are one query or expression. Others fail
  with error 50000.
- Row-level security and column encryption of another database do not apply.
- `IDENT_CURRENT('other.dbo.t')` is NULL.
- The text of error 547 for a foreign key of another database does not name the key.

## Conversions of columns and assigned values

Measured on SQL Server 2022: `ALTER COLUMN` between 25 types in all 600 pairs, with one
value and one NULL.

- `ALTER COLUMN` uses the conversion of `INSERT ... SELECT` for every pair that it did not
  support. It refused about 140 pairs, for example `datetime` to `varchar`.
- `ALTER COLUMN` from `money` to an integer type cut the value. It now rounds: 2.5 is 3.
- `money` in a `char` or `nchar` value stands at the right end.
- A binary value for a `char` column was stored as the text of its hexadecimal form. For
  a `varchar` column it was stored as bytes, so comparisons with text did not find it.

Known differences:

- `ALTER COLUMN` from `xml` to a binary type fails with error 50000.
- Error 3621 is missing after 295 and 8169 of `ALTER COLUMN`.
- A binary value that is not XML gives error 9420 instead of 9403.

## Disabled constraints and indexes

Measured on SQL Server 2022.

- Storage holds only enabled constraints. `NOCHECK CONSTRAINT` removes the clause from the
  stored table and `CHECK CONSTRAINT` declares it again from the catalog. Before, a write to
  a table with a disabled constraint failed with error 50000 in a transaction, with a trigger
  and in `MERGE`. A file of an older version still uses that path until the constraint
  changes its state.
- `ALTER INDEX ... DISABLE` works for `UNIQUE` constraints and nonclustered primary keys. It
  disables the foreign keys that use the index (message 1992). A disabled clustered index
  also disables the other indexes of the table (message 3750).
- `CREATE TABLE` numbers constraints and indexes from the last to the first. An `INSERT` that
  repeats several keys names the one with the lowest number.

Known differences:

- `NOCHECK` and `CHECK CONSTRAINT` copy the rows of the table.
- When an `UPDATE` or a `MERGE` repeats several keys, the error can name another key.
- When several constraints fail in `WITH CHECK CHECK CONSTRAINT ALL`, the error can name
  another constraint.
- A constraint that stands between two columns of `CREATE TABLE` counts as one after them.
- `ALTER INDEX ... DISABLE` of a clustered index of a temporary table fails with error 50000.
  (`ALTER INDEX ... SET` on a disabled index now reports error 1973 as on the server.)

## GROUP BY ALL

`GROUP BY ALL` with a `WHERE` clause returns also the groups without a row that meets the
condition. The binder groups all rows and lets only the aggregates of the select list,
`HAVING` and `ORDER BY` see the condition.

- A variable assignment (`SELECT @x = COUNT(*) ... GROUP BY ALL`) with a `WHERE` clause fails
  with error 50000. The JSON aggregates also do.

## Common types of two values

Measured on SQL Server 2022: 15 expressions with values of 25 types on both sides (9375
statements).

- `sql_variant` outranks every type in `CASE`, `COALESCE`, `IIF`, `UNION`, `VALUES`,
  `GREATEST` and `LEAST`. Before, the type of the first value won, and the client got the
  stored form of the variant or a conversion error. `UNION`, `INTERSECT` and `EXCEPT` compare
  variants by value.
- `uniqueidentifier` outranks text.
- A `datetime`, `time` or `datetime2` beside a type with fewer digits keeps its digits.
- `number - datetime` is a `datetime`. The arithmetic counts ticks of 1/300 second.
- A comparison of a `datetime` with a decimal, `money` or `bigint` converts the number.
- A comparison of `tinyint` or `smallint` with a binary value uses `int`. Before, `7 = 0x0107`
  was true.
- A `bit` takes the type of a decimal operand, so `@bit * 0.5` fails for 1 (error 8115).
- An overflow of `tinyint` or `smallint` arithmetic is error 8115 instead of 220.
- `CONCAT` reads a binary value as UTF-16 when another argument is Unicode.

Known differences: a conversion error in a later member of `UNION ALL` arrives after the rows
of the first members; message 3606 is not sent.

## Types of a recursive member

Each column of a recursive member must have exactly the type of the anchor, with length,
precision, scale and collation. Anything else is error 240, which earlier versions did not
have. An untyped NULL is an `int`, and in the recursive member it takes any type. Measured on
SQL Server 2022 with all pairs of 43 types.

## TYPE_ID, TYPE_NAME and TYPEPROPERTY

They find alias types and table types, with a schema or in the default schema. Before,
`TYPE_ID('dbo.name')` was always NULL. Known differences: a table type has a number of its
own sequence; `TYPE_ID(' int')` ignores the space.

## Argument types of the built-in functions

Measured on SQL Server 2022 with 159 calls and 29 argument types.

- `STRING_SPLIT` returns `ordinal` only when the third argument is 1. Before, `SELECT *` always
  had the column, and `INSERT … SELECT * FROM STRING_SPLIT(…)` failed with error 213.
- `<<` and `>>` are operators with the precedence of `+`. The shift, `GET_BIT`, `SET_BIT` and
  `BIT_COUNT` work on the bits of the declared type or on the bytes of a binary value. Before,
  `RIGHT_SHIFT(-1, 1)` was -1. These functions, `GREATEST`, `LEAST`, `DATE_BUCKET` and
  `IS DISTINCT FROM` depend on the server version, not on the compatibility level.
- Text becomes a `float` for the mathematical functions, so `SIN('x')` is error 8114 instead of
  NULL. `DEGREES` and `RADIANS` return the type of an integer, `money` or decimal argument.
- `STR` rounds 17 digits half away from zero. `POWER(0, -1)` is error 8134.
- `CONVERT` from text to text ignores the style. Before, `CONVERT(varchar(30), '2024-02-29', 101)`
  returned `02/29/2024`.
- `SOUNDEX` ends at the first character that is no letter, and `H` and `W` separate equal codes.
- A decimal, `money` or binary argument of a date function is a `datetime` first. Empty text is
  1900-01-01.
- `AT TIME ZONE` keeps all seven digits. A time that the clock skips moves to the summer time, and
  a time that occurs twice is the first one.
- `sql_variant` converts by the rules of its base type, with error 529 also in `TRY_CAST`.
- Positions and lengths are `int`, or `bigint` for text of the type max.

At levels below 160 the server also refuses `TRIM(LEADING …)` and `WINDOW`, and at level 100
`STRING_SPLIT`, `TRY_CONVERT` and `WITHIN GROUP`. PocketTSQL accepts them.

Known differences: the last digit of `TAN`, `COS` and `COT` comes from the mathematical library of
the platform; `CHECKSUM` of decimals and Unicode text; `NCHAR` of half a surrogate pair is NULL;
the constant-folded nullability of some calls; the text of error 13609; `CONVERT` of XML with a
style (6358); error 242 for a day that does not exist is 241.

## Message 8153

An aggregate that reads a NULL sends "Null value is eliminated by an aggregate or other SET
operation." once for each statement, after the rows and before the end of the result set. It does
not appear with `ANSI_WARNINGS OFF`, for `COUNT(*)`, `STRING_AGG` and `PIVOT`, or for `MIN` and
`MAX` of a whole table that read one end of an index. Measured on SQL Server 2022.

Known differences: `SELECT MIN(a), MAX(a)` with an index on `a` sends no message. A plan of the
server that stops early, such as `TOP 1` over groups, or that aggregates below a `LEFT JOIN`, can
leave the message out.

## Column types of joined queries

The join planner had its own rules for the type of a computed column. `COALESCE(int, bigint)` was
an `int`, `UPPER` of a `varchar(10)` was `nvarchar(max)`, and `ISNULL(x, 0)` was nullable. Now the
binder gives the types, as for any other query. Measured with 100 expressions in both kinds of join.

## Conditions of joined queries

Measured on SQL Server 2022 with 644 joined queries: conditions in `ON`, `WHERE` and `HAVING`, keys of
two types, grouping and order. Three kinds of query gave wrong rows and are correct now:

- `LEFT JOIN … WHERE ISNULL(x.v, '') = ''` lost the rows without a match. The planner changed the join
  to an inner join for any comparison that names the table. `COALESCE`, `CASE` and `CONCAT` had the same fault.
- A `varchar` key and an `nvarchar` key did not match in `JOIN`, `IN` and `EXISTS`.
- `decimal` or `money` compared with text used the text as written. The server first converts it to the
  type of the number, so `1.24 = '1.239'` is true for a `decimal(9,2)`. Text that is no number gives
  message 8114 or 235.

More than 10,000 random joins of two to four tables were compared as well, with 3,000 random queries
that use derived tables, common table expressions, `APPLY`, windows, set operators, `ROLLUP`,
`CUBE`, and `UPDATE` or `DELETE` with a join. They showed these faults, all corrected:

- An equality in `ON` between two tables that were already joined had no effect next to an outer join,
  as in `x CROSS JOIN y LEFT JOIN z ON z.s = x.s AND y.id = x.n`.
- `NOT IN (SELECT …)` kept the rows for which an outer join gives NULL.
- `COUNT(y.id)` or another aggregate over a `LEFT JOIN` on a unique key failed with message 50000.
- A join of a table with itself on its key and on a nullable column kept the rows with NULL in that column.
- `ORDER BY g, h` gave message 169 when both aliases name the same expression.

Not the same: which one of two equal values, such as `'abc'` and `'Abc '`, stands for its group, and
which of two conditions joined by `AND` comes first when one of them fails with an error.

## Writes: cascades, unique keys and the order of errors

Measured on SQL Server 2022 with 6,100 random writes and 340 selected ones.

- `ON DELETE` and `ON UPDATE` actions of a foreign key fire the AFTER triggers of the tables that they
  change, innermost first and before the trigger of the written table. `@@ROWCOUNT` is the number of
  changed rows of that table. Without a changed row these triggers do not run, and an `OUTPUT` clause
  that sends rows to the client also turns them off.
- Unique keys hold at the end of a statement. `UPDATE t SET id = id + 1`, two rows that exchange their
  keys, and a `MERGE` that inserts a key it also deletes gave message 2627. SQLite checks every row, so
  after such an error the rows are written again in an order in which each key is free. Rows that
  exchange their keys get a value in between. Change tracking, change data capture, the history of a
  system-versioned table and the triggers of referencing tables do not see this value. With `OUTPUT` the
  order of these rows can differ: the server sends them in the order of its plan.
- If a statement repeats several keys, the message names the one with the lowest index id, and its lowest
  value.
- A row is checked for NULL first (515), then for a repeated key (2627, 2601), for `CHECK` (547) and for
  references (547). NULL and the conversion of values follow the order of the column list.
- The rows are checked one after another, so the first row that fails gives the error, and it is the last one that
  uses an identity value. References of the written table to itself come after all rows.
- `MERGE` refuses the same action twice for one kind of `WHEN` (10714), a clause after one without a
  condition (5324), and an action that does not belong to the clause (10710, 10711).
- `MERGE … WHEN MATCHED THEN DELETE` accepts a target row that several source rows match.
- `@@TRANCOUNT` inside a writing statement counts the transaction of the statement: 2 in autocommit mode
  and 1 in the batch of `INSERT … EXEC`. `COLUMNS_UPDATED()` is empty in a DELETE trigger.
- An INSERT that fails uses the identity values of all rows up to the one that fails. Beyond 4,096 rows,
  with `TOP`, a trigger or a sequence, only one value is used if a value of the row is at fault.

Known differences, which depend on the plan of the server: in rare cases the repeated key that the
message names; in a `MERGE` with DELETE, `CHECK` against a repeated key; a column with `DEFAULT @@TRANCOUNT`.
A value of a later row that cannot be converted hides the broken foreign key of an earlier row in an `UPDATE`, and in an
`INSERT` into a table with a trigger.

## Suppressed arithmetic errors, silent truncation and INSERT … EXEC

Measured with SQL Server 2022 and SqlClient.

- A new session has `ARITHABORT OFF`, so `@@OPTIONS` is 5432. SQL Server Management Studio turns it on.
- With `ANSI_WARNINGS OFF` and `ARITHABORT OFF` an arithmetic error gives NULL. After the rows the client
  gets message 3606 (overflow), 3607 (division by zero) or 3622 (floating point operation), one of each
  for a statement. `ARITHIGNORE ON` hides 3606 and 3607.
- With `ANSI_WARNINGS OFF` text and binary values are cut to the length of the column without an error.
- `INSERT … EXEC` reports a value that does not fit with message 8114, or 8152 for text and binary. A
  conversion that is not allowed (257) ends the statement only. A wrong number of columns (213) ends the
  batch. `TRY` catches both.

Known differences: `INSERT … EXEC` with `ANSI_WARNINGS OFF` stores NULL for an overflow, and the server
gives 8114; the messages of the executed batch are lost after 257; 257 does not name the procedure; an
INSERT into a table with computed columns can send 3606 or 3607 for them.

## Row order without ORDER BY

SQL Server promises no order without `ORDER BY`, but `TOP`, `STRING_AGG` and `SELECT @s += …` depend on
it. Measured with SQL Server 2022 on small tables, and applied to queries without `ORDER BY`:

- A scan of one table follows the clustered index, or the narrowest index that holds every column that
  the query reads. A view, a derived table, a common table expression and an inline function pass the
  order on.
- Rows with window functions follow the last window of the select list.
- `DISTINCT` sorts by all columns, and `ROLLUP` puts each total after its groups.
- `GROUP BY a, b` with an aggregate sorts by `b, a`. Other numbers of keys keep their order.
- A cursor, and an `UPDATE` or `DELETE` with `TOP` or `SET ROWCOUNT`, take the rows in the order of the
  same scan, also in temporary tables. Except for `TOP (1)` as a constant, an `UPDATE` does not follow an
  index whose key it changes (with `TOP … PERCENT` it does), and a change of a unique clustered key follows
  another index only if that index holds every column.

Known differences: joins, `UNION`, `CUBE` and `GROUPING SETS`; tables of some thousand rows, where the
server uses hashing; an index hint; a table whose clustered index was dropped. The rows of `OUTPUT` of an
`UPDATE` come in the order of insertion; the same rows are changed. `WITH q AS (SELECT TOP (1) * FROM t)
DELETE q` can take another row if `t` has a narrower index, because the server reads only the columns it needs. `TOP` with a condition on
an index can be slower than before, because the rows are sorted first.

## Names in modules of another schema

Measured with SQL Server 2022. A name without a schema in a view, procedure, function or trigger of the schema
`x` means `x.name` if that object exists, and then `dbo.name`. This holds for tables, views, table functions,
synonyms and sequences in queries, `INSERT`, `UPDATE`, `DELETE` and `MERGE`. It does not hold for `EXECUTE`, DDL,
`TRUNCATE TABLE`, `OBJECT_ID` and similar functions, and dynamic SQL, which look only in `dbo`. This engine read
`dbo.name` everywhere before.

- `COL_LENGTH`, `INDEX_COL`, `IDENT_CURRENT`, `IDENT_SEED`, `IDENT_INCR` and `HAS_PERMS_BY_NAME` accept every form of
  a name, such as `[dbo].[t]`, `db..t` and `#t`. A name without a schema means `dbo`, not any schema.
- A `MERGE` without its semicolon fails with 10713. This engine accepted it.

Known differences: `sys.all_columns` has no columns of system views here.
(`IDENT_SEED`, `IDENT_INCR` and `IDENT_CURRENT` on single-table views now resolve the base table's
identity column; `HAS_PERMS_BY_NAME` validates permission names, sub-securable classes and columns.)

## Options of functions, CREATE SCHEMA, DROP TYPE and sequences

Measured with SQL Server 2022:

- `RETURNS NULL ON NULL INPUT`: a call with a NULL argument gives NULL and does not run the body. `EXECUTE` runs it.
  `sys.sql_modules.null_on_null_input` shows the option.
- `CREATE SCHEMA` with elements creates the tables first, whatever their order and foreign keys, and then the views in
  the order of the text. An error (followed by 2759) leaves neither the schema nor any of its objects.
- `DROP TYPE` fails with 3732 while a table column, a sequence, or a parameter/result of a module has the type.
- The values in `sys.sequences`, `INFORMATION_SCHEMA.SEQUENCES`, and `sys.partition_range_values` are `sql_variant` with their declared base types, and sequence cache overflow emits informational message 11729.

## System objects in the catalog

The names, ids and columns of the 2518 system objects of SQL Server 2022, of the 110 system objects in an empty
database, and the rows of `master.dbo.spt_values` are part of the engine. `sys.objects`, `sys.columns`, `sys.all_*`,
`sys.system_*`, `sysobjects`, `syscolumns`, `OBJECT_ID`, `OBJECT_NAME`, `COL_NAME` and `OBJECTPROPERTY` use them, so
queries that take many rows from these views to make numbers give the same count as the server. An object in these lists
can still be one that the engine does not have.

A system view needs its schema: `SELECT * FROM database_principals` gives error 208, as on the server. Only the old
`sys*` views, such as `sysobjects`, are found without one. Babelfish accepts both forms, so its suite `JDBC/BABEL-3036`,
which reads `database_principals`, is no longer in the list of passing suites.

A window with `ORDER BY (SELECT NULL)`, a variable or the like reads the rows in the order of the index that the server
scans.

Known differences:

- The system tables in `sys.objects` have negative ids here (3 to 98 on the server), and every version shows the list of
  2022. Their indexes are missing in `sys.indexes`, and `spt_values` in `sys.tables` of `master`.
- `sys.all_columns` has 2286 rows on the server whose object no view shows. They are missing here.
- `create_date` of system objects is a constant.
- An UPDATE through a derived table with such a window numbers the rows in the order of the clustered index.
- With an ORDER BY of the query itself the server can choose another index for such a window.
- `WHERE n <= 10` on the numbers of billions of rows reads all of them. `TOP (10)` does not.

## Recorded answers of the server

The SQL of 798 Babelfish suites (47,108 batches) ran on SQL Server 2022, and the results, types and errors were kept.
Our answers are compared with that record, not with the output of Babelfish. The first rules that it showed:

- `CREATE VIEW v AS (SELECT 1 + 1)`, with parentheses, gives 4511 too.
- `CAST` and `CONVERT` take only system types: 243, with state 2 for an alias type and state 1 for an unknown name.
- With several savepoints of one name, `ROLLBACK TRANSACTION name` ends the last of them, and the next one goes to the
  savepoint before. What a second rollback to the only savepoint of a name does is not measured yet.
- A trigger can roll back to a savepoint of the trigger that fired it.
- `UNIQUE (a DESC)`, `PRIMARY KEY (a)` and `FOREIGN KEY (a)` can follow a column without a comma.
- A variable or parameter holds the declared length on every path: `SET`, `SELECT @a = …`, arguments and `FETCH` cut the
  value, and fill `char`, `nchar` and `binary`.
- In `UPDATE … SET q.a`, `q` is the target as the statement names it. The alias of another name for the same table gives
  4104. `UPDATE t … FROM x.t` finds the table of schema `x` when no other relation has that name.
- After 214, for `sp_prepare` with a `varchar` text for example, the batch goes on.
- Errors 222, 1088, 1750, 4701 and 4936 that nothing catches end the batch and roll the transaction back.
- A computed column cannot use another computed column: 1759. `VALUES` without column names gives 8155.
- `sysname` in `CREATE TABLE` takes no NULL by default, but `ALTER TABLE … ADD` lets it take NULL.
- `GROUPING_ID()` without arguments is 0.
- `INSERT … EXEC` cannot be nested: 8164, and the procedure goes on. If the procedure changes the target table, the
  error is 556. A new index counts as a change, `TRUNCATE` does not. Rows of `FOR XML` without `TYPE` give 6819, and rows
  of `FOR JSON` give 13602.
- Arguments for a procedure without parameters give 8146.
- `GOTO` cannot jump into a `TRY` or `CATCH` block from outside: 1026. It can jump into `WHILE`, `IF` and `BEGIN` blocks.
- An alias `''` and a name `[]` give 1038. `""` as an object name is still accepted (known difference).
- The type of `FETCH NEXT` is checked before that of `OFFSET`: 1060, then 10743. `FETCH` from a variable that is not a
  cursor gives 16948 before the batch runs.
- Only blanks can stand before the digits of a `money` text. `COLLATE` on a number, date or binary value gives 447.
- `TEXTIMAGE_ON` for a table without large values gives 1709.
- A procedure that ends the transaction inside a trigger gives 3609, without 266.

Measured on SQL Server 2022 (16.0), on 2026-12-24:

- `ROLLBACK TRAN s` ends the savepoint `s`. A second `ROLLBACK TRAN s` goes to an earlier savepoint with that name, or
  gives 6401 and changes nothing. Before, the second one took back the rows after the first one as well.
- `RETURN` with a value outside a procedure or a scalar function gives 178.
- `sp_prepare` sends the columns of a text with one query. If the text has an unknown name, it gives the error and 8180,
  and the handle is NULL. `@options` takes only 1. For a single `INSERT`, `UPDATE` or `DELETE` the server also sends an
  empty result and finds unknown tables; here such a text only gets its handle (known difference).
- An unknown handle gives 8179 with state 4 for `sp_execute` by name, 1 by number, 6 for `sp_prepexec` and 8 for
  `sp_unprepare`.
- `sp_executesql` with an empty text ignores its arguments.
- `geometry`, `geography` and `hierarchyid` are in the table of type pairs too (207 more pairs for each operation). They
  have no operators: 403, also with NULL. `hierarchyid` compares with character and binary values. A conversion to or
  from another type is 529 if it is explicit, and 206 or 257 if it is not. A client gets a `hierarchyid` with its CLR
  type, and so for `geometry` and `geography`.
- `CREATE TYPE … FROM` refuses `sysname`, `rowversion`, the CLR types and other alias types with 222, and `xml` with
  15226. The name of a type has at most a schema: 117. 218 and 222 roll back the transaction.
- The options of `CREATE TABLE` are after `ON`, `TEXTIMAGE_ON` and `FILESTREAM_ON`. `WITH (…) ON …` is 156, and an
  option of an index, such as `PAD_INDEX`, is 102. The errors of memory-optimized, ledger and FILESTREAM options
  (41321, 10779, 37349, 33411, 1716) are missing here.
- The words `lax`, `strict` and `append` of a JSON path are in lower case and need no space behind them.
- `OPENJSON` gives no row for an empty object, also with a `WITH` clause. With `strict`, an empty or scalar value is
  13611. A document that is a scalar is 13609 up to SQL Server 2022, for each JSON function.
- A date text needs a space before the hour: `2025-06-0314:30` is 241. `2025-06-03+01:59` is a date with an offset.
- `DATEDIFF` and `DATEDIFF_BIG` give 535 if the number does not fit, also for nanoseconds.
- `CONVERT(varbinary(n), text, style)` takes only the styles 0, 1 and 2: 9809. `varbinary(max)` ignores another style.
- `STR` takes only integers for its length and its decimals: 8116.
- An operand type clash (206) and a wrong number of values (213) end the batch, or the procedure, and keep the
  transaction. Only 206 of a procedure argument lets the batch continue.
- `THROW` without arguments always ends the batch, also for an error such as 8134 or 2627 that lets a batch continue. A
  thrown conversion error rolls the transaction back. `@@ERROR` is 0 after `END CATCH`.
- A write in a doomed transaction (3930) ends only its statement if `XACT_ABORT` is `OFF`; `DROP` of a table, view, index,
  synonym, sequence or module ends the batch and the transaction. Table variables stay writable. 3998 follows at the end
  of the batch, also after another error.
- A caught 266 dooms the transaction, and so does a caught 3701 with `XACT_ABORT ON`.
- `DB_NAME`, `TYPE_NAME`, `SCHEMA_NAME`, `COL_NAME`, `STATS_DATE` and the like convert their ids to `int`, with the errors
  of that conversion. The functions that take a name refuse `xml` and `sql_variant` with 257.
- `CHARINDEX` searches only character and binary values. `SUBSTRING` and `STUFF` take no `money`, and `ROUND` takes no text
  for its length: 8116.
- `bigint` that does not fit `tinyint` or `smallint` is 8115, not 220. An `int` that does not fit `char(n)` is `*` and spaces.
- `NEWSEQUENTIALID()` works only as the whole default of a column: 302.
- `xml` becomes UTF-16 with a byte order mark as a binary value, and 6354 if it does not fit.
- `STDEV`, `VAR` and their relatives give 8115 if the sum of the squares is too large for `float`.
- A comparison of a `tinyint` or `smallint` variable with a text variable converts the text to `int` on the server. Here
  it converts to the smaller type, so a text such as `300` is an error (known difference; with a column both agree).
- After `SET LANGUAGE`, a repeated `SELECT` or `INSERT` uses the names of the new language. The compiled statements serve
  only `us_english`, because they kept the names of the language before.
- The arguments of `DATEFROMPARTS` and its relatives, and of `OBJECT_NAME`, become integers by the rules of an assignment.
- `FOR XML AUTO` and `FOR JSON AUTO` look through a table expression that has an alias, and name the element after the
  table inside it. Without an alias the table expression gives its own name. Two readers of one table have two elements.
- A date with the year first is read as year, day, month under `dmy`, `ydm` and `dym`, for `datetime` and `smalldatetime`.
- `COMMIT` in the source of `INSERT EXEC` gives 3916 only when it would end the transaction of the `INSERT`.
- An error that ends the batch also ends a transaction that cannot be committed. The client gets no 3998 then.
- Error 1752 ends the batch or the procedure in which it occurs, and `CATCH` in the caller finds a usable transaction.
- A trigger is in the schema of its table: another schema gives 2103.
- A parameter with a table type needs `READONLY` (352), and no other parameter can have it (346).
- A binary argument is cut to the length of its parameter, like text.
- `OUTPUT INTO` a table with an identity column works while `IDENTITY_INSERT` is `ON`, and makes the value itself.
- In a function, `EXEC` can call another scalar function. A procedure gives 557.
- The last instant of `datetime2` becomes `9999-12-31 23:59:59.997` as `datetime`. The same `datetimeoffset` gives 242.

Known difference: the server does not calculate a computed column when a row is written, unless the column is `PERSISTED`
or in an index. SQLite calculates it, so a row for which the expression fails (such as a division by zero) is refused here.

## Random queries compared with the server

8,000 random queries (joins, `APPLY`, subqueries, grouping sets, windows and set operators, all with
`ORDER BY`) were run on SQL Server 2022 and on this engine. They showed these faults, all corrected:

- `GROUP BY ()`, `ROLLUP`, `CUBE` and `GROUPING SETS` over no rows returned a total. The server returns no
  row; only an aggregate without `GROUP BY` returns one.
- `NOT BETWEEN` in a joined query dropped the row when one bound is NULL and the other bound already
  shows that the value lies outside.
- `COALESCE` is nullable if any argument is, except after a leading constant that needs no conversion.
- Arithmetic of `float` and `real`, `ROUND`, `FLOOR`, `CEILING` and `SIGN` are not nullable when their operands
  are not, unless an operand needs a conversion that can fail.
- An integer constant in a set operation with a decimal is as wide as its digits.

Known differences: which of two equal texts stands for its group (173 queries); the presence of message
8153, which depends on the plan of the server (about 130); the last digit of an `AVG` of `float`, which
depends on the order of the additions (1); an error that the server reports twice (1).

## Errors of running statements

60 run-time errors were measured on SQL Server 2022 in `UPDATE`, in `SELECT`, in a transaction and in `TRY`:

- 214 (separator of `STRING_SPLIT`), 536, 537, 9812, 9818, 9819, 9820 and 9828 end only the statement. The batch ended
  before. An error that the compiler finds, such as 536 for `LEFT('abc', -1)`, still ends the batch.
- 235, 281, 8672, 13607, 13608, 13609, 13622, 13623, 13624 and the errors of XML texts (94xx) end the batch, also from a procedure or
  a dynamic text, and roll back the transaction. They make it uncommittable when `CATCH` handles them.
- Message 3621 follows also 242, 512, 517, 535, 537, 9809 and the errors of the first group in a write.
- A `SELECT INTO` that fails while it reads rows leaves the empty table. Only the rollback of a transaction
  removes it.
- `STRING_ESCAPE` with an unknown type gives 13622, or 8116 if the type is NULL. It gave NULL.

Known difference: `ROUND` of a decimal that overflows has state 8 and not 2.

## Constants of a statement

Measured with SQL Server 2022.

An expression without columns is evaluated once, before the statement reads a row. `SELECT 1/0 FROM t WHERE id > 7`
and `UPDATE t SET n = 'x' WHERE id > 7` fail even if no row matches. This holds for literals, variables and functions
such as `GETDATE` and `DB_NAME`. FROM comes first, then WHERE, then the select list. An UPDATE evaluates WHERE before SET.

The server does not evaluate the constants

- of a query that compares a unique key of every table with constants for equality;
- of a query with a condition that is never true, such as `1 = 0`, `c = NULL` or `c = 1 AND c = 2`, or with `TOP 0`;
- of a query without FROM, before a row needs it;
- inside `CASE`, `COALESCE`, `NULLIF`, `IIF` and `CHOOSE` if the expression reads a column. `ISNULL` evaluates both arguments,
  unless its first is a column that is NOT NULL or that a condition such as `c > 7` keeps from being NULL;
- that a condition on the rows of `VALUES` or of a `SELECT` without FROM removes, since the server computes these rows;
- in the select list of `EXISTS`, and in columns of a derived table, CTE or view that nothing reads;
- in the arguments of aggregates without `GROUP BY`. `COUNT(1/0)` then gives the number of rows, because the constant
  cannot be NULL. `COUNT(ABS(1/0))` fails, and so does
  `COUNT(CAST('x' AS int))` over a row, because the result of a conversion can be NULL;
- in the conditions of `IF` and `WHILE`;
- that an `UPDATE TOP (1)` assigns, and in an `INSERT TOP (1)`;
- that only convert a value, such as `'x'` for an `int` column, in an UPDATE of a column of a foreign key or of the key
  that it refers to, and in a DELETE from the table that it refers to. The same holds for an UPDATE of one table that
  gives a column of a unique index a value computed from a column, or a column of the clustered key a number, and for one
  that finds its rows by an index with a column that it writes. If such an UPDATE also computes a value, for example from
  a variable, a function or `DEFAULT`, or reads a column that the index does not have, the server converts all values first.

The constants of an `OUTPUT` list follow the same rules, and also come first in `INSERT … SELECT`. A `MERGE` evaluates those of ON
and OUTPUT, and those of SET or VALUES if it has one WHEN clause. It never evaluates the constants of a condition after WHEN.

Known differences: `APPLY (VALUES …)`, a conversion that `UNION` adds, and `INSERT … SELECT … OUTPUT` into a table with a trigger do not evaluate their constants first. The server gives 8152 for some
constants that are too long, and 2628 here. A query of `sys.objects` by `object_id` counts as a query of many rows. A condition
on the rows of `VALUES` can still fail for a constant next to it, and never fails before the first row. A cursor
fails at `OPEN`, and the server at `FETCH`. The server finds more conditions that are never true, such as `k = 9` with
`CHECK (k <> 9)`. It does not count `tag = N'x'` as a search by a unique key if `tag` is a `varchar`.

## Two OUTPUT clauses and nested writes

Measured with SQL Server 2022.

A write can have `OUTPUT … INTO t OUTPUT …`. The first list is stored and the second goes to the client. The other order is a
syntax error. As with one list for the client, the table must not have an enabled trigger (334).

`INSERT t SELECT … FROM (UPDATE … OUTPUT …) AS x WHERE …` stores the rows of a nested INSERT, UPDATE, DELETE or MERGE. Both
writes succeed or neither does, and `@@ROWCOUNT` counts the rows of the INSERT. The nested write can have triggers. The
target cannot be a view (354), have a trigger (355) or a foreign key in either direction (356). The query has no TOP, ORDER BY, GROUP BY,
HAVING, DISTINCT, aggregate, window function, subquery, join or UNION (5322, 5323, 5329, 10716 to 10732).

An OUTPUT list reads a column only through `inserted`, `deleted` or the name of another table of the statement. A name alone is
error 207, a subquery is 10705 and `*` is 102.

Known differences: some errors that the server finds before the batch starts come from the statement itself, such as a wrong
list for a temporary table.

## The first row that fails

Measured with SQL Server 2022.

The server writes and checks one row after the other. A write with OUTPUT that fails has sent the columns and the rows
before the bad row. `INSERT … EXEC` stores these rows, although the inner write is undone. The first bad row gives the error, so
`INSERT t VALUES (1, 1), (1, 1), (9, NULL)` fails with 2627 and not with 515. Expressions such as `1/0` in VALUES are computed
before the first row, and constants such as `'x'` for an int are converted row by row.

SQLite reports only the error. A failed write therefore runs again with TOP, in a scope that is undone, to find the first bad row
among the first 4096. This happens only for a write that sends rows to the client or whose table has a constraint.

Known differences: an UPDATE that repeats a key sends no rows, and its duplicate does not hide the error of a later row. No rows are
sent by an UPDATE that also assigns a variable, by a write that calls `NEXT VALUE FOR` or by `INSERT … OUTPUT … EXEC`. The server can
sort the rows of `INSERT … SELECT` by the clustered key, and ignores an ORDER BY that changes no value, so other rows can come first.
For a value that is too long for a temporary table, the server gives 2628 or 8152 for the same statement; it is always 2628 here.

## GENERATE_SERIES

`GENERATE_SERIES` is a virtual table, so `APPLY` can pass columns to it. The arguments must have one type:
`tinyint`, `smallint`, `int`, `bigint`, `decimal` or `numeric`; others give 5373 or 8116. The result has the type of
the arguments, and for decimals the precision and scale that hold all of them. A step of 0 gives 4199. A falling
`tinyint` series without a step is empty. Measured on SQL Server 2022 with 55 calls.

## The IDENTITY function

`SELECT IDENTITY(type, seed, increment) AS name, … INTO t` numbers the rows in the order of the query. The errors
177, 1057, 2749, 2753, 8108 and 8109 are those of the server. Known differences: an overflow of the type sends
message 3621 and not 3606, and a query that fails does not use up numbers.

## Long and deep statements

A statement that nests deeper than the stack of its thread gets an error. It
never ends the process, which other sessions share.

- The parser refuses deep parentheses, subqueries and blocks with 191, and later
  stages refuse with 8631. The exact depth differs from the server.
- A condition can have any number of terms joined by `AND` or `OR`. The parser
  makes a balanced tree of a long one. More than 1000 terms joined by `AND` over
  a derived table still give 8631.
- About 500 operators in one arithmetic or text expression give 8631. The server
  accepts some thousands.
- A compound query can have more than 500 terms.
- `CASE`, `IIF`, `COALESCE`, `NULLIF` and `CHOOSE` nest together to level 10, and
  then give 125.
- The threads of the server have 64 MB of stack. An embedded session that calls
  a procedure from a thread of unknown size runs the batch on such a thread.

## Errors, @@ERROR and transactions

Measured on SQL Server 2022 (16.0), on 2026-12-24, with about 6,000 batches:
- A procedure without a RETURN value returns 10 minus the highest severity of its
  own errors. Errors in a text that it runs or in a trigger do not count.
- A system procedure that fails returns 1.
- XACT_ABORT has the value of the place where the error happens.
- `INSERT ... EXEC` that fails still sends the errors of the module.
- A trigger can end the transaction and begin another one. 3609 comes only when
  no transaction is left.
- `@@ERROR` after a write is the last one of its trigger. `GOTO` and labels keep it.
- `THROW` and `RAISERROR` use the state modulo 256.
- A definition that does not compile (207, 1038, 1909, 1919, 2705, 2715, 2749,
  8111, 8147, 8168) in the batch of the client rolls the transaction back, and
  TRY in the same batch does not catch it. In the text of `EXEC` only the text
  ends.
- A procedure, function, view or trigger that does not compile leaves the
  transaction open. A view with 4506 or 4511 rolls it back.
- A constraint whose key is missing (1750 with state 1) rolls back. One that is
  written wrong (1750 with state 0) ends the batch.
- An error of severity 15 in the text of `EXEC` never ends the caller, also with
  XACT_ABORT ON.
- `CREATE DATABASE`, `ALTER DATABASE`, `BACKUP` and `KILL` fail inside a
  transaction with 226, 3021 and 6115.

- An OUTPUT value that does not convert to the variable of the caller gives 8114,
  ends the batch and rolls the transaction back.
- `IS_MEMBER` is NULL for a role that does not exist, and 1 for the own name.
- `CONVERT(binary(n), '', 2)` is empty and has no zeros behind it.
- `FORMAT` of a datetime has three digits of a second, as in `.997`.
- In `LIKE` and `PATINDEX` a range written backwards, as in `[c-a]`, matches
  nothing. A range follows the order of the collation, and nvarchar text with a
  `SQL_` collation has the Windows order.

- `STRING_AGG` with several grouping sets gives 8710, unless the query also has a
  `DISTINCT` aggregate other than `MIN` and `MAX`. Two of them in one query
  give 8711 unless the order of one starts with the order of the other. The server also takes different orders if they
  start with a column that is unique in the result, and this engine does not.
- `BETWEEN` compares the value with each bound on its own, with the type and the
  order of that pair: `CAST('2023-12-31' AS date) BETWEEN '2023-12-31T23:59:59'
  AND <datetime2>` is true, because the text becomes a date.
- `ROUND` of a float rounds the exact stored value: 2.675 gives 2.67.
- A grouping key that other keys hold is computed from them. With
  `ROLLUP (a, ISNULL(a, 0))` the total shows 0 and not NULL. A `CAST` of a column to
  its own type is the column.
- `ISNULL` converts an nvarchar replacement to the code page of a varchar value.
- `NULLIF` and `COALESCE` give a literal the number of its digits as precision in
  decimal arithmetic.
- The rows of `VALUES` in an `INSERT` share one type before the table converts
  them. `(1), ('7.5')` gives 245 also for a decimal column, and `(1), ('01')` is
  valid for a datetime column. `(1.5), (<date>)` gives 206.
- Binary values of different lengths compare as if zeros followed the shorter one,
  also in `IN`, `BETWEEN`, `CASE` and `NULLIF`. A tinyint or smallint that depends
  on a column cuts the bytes to its width, and a variable does not.
- NUL has no weight in nvarchar text, so `N'a' + NCHAR(0) = N'a'`.
- A conditional of char(n) and binary(n) has type char, and one of char(n) and
  varbinary(n) has type varchar.
- An argument of `EXEC` is a constant, a variable or a name. `EXEC p 1+1` and
  `EXEC p (1)` give 102. A `sql_variant` parameter keeps the type of the constant.
- `DBCC CHECKIDENT (t, RESEED, n)` on a table that never had a row makes `n` the
  first value. Later it makes `n` plus the increment the next one.
- The first bad row decides the error of an `INSERT`, also with triggers. In one
  row a foreign key (547) comes before a unique key (2627).
- A float becomes text from its first 17 digits, rounded half away from zero:
  `CAST(100.0025e0 AS varchar(30))` is `100.003`.
- `BEGIN TRY` sets `@@ERROR` to 0. `INSERT ... EXEC` whose module fails uses no
  identity value.

About 7,000 random queries over three joined tables (joins, APPLY, groups,
windows, set operators, writes with OUTPUT) gave the same values, except which of
several equal texts (`Open`, `open`) a group shows, the order of equal rows in
`STRING_AGG`, and the last digit of a float.

Known differences: a missing column in a CHECK constraint is caught as 207, not
1750; a column name in a
default or a computed column gives 207 instead of 128 or 102; `ALTER TABLE ... SWITCH` between unlike tables gives 4943
instead of 4913; 8710 and 8711 also come where a WHERE clause that is never true lets
the server drop the aggregate; a constant such as
`CAST(7 AS tinyint)` never cuts a binary value; `<datetime> / 2` gives 257 and not
260; a second 102 for `EXEC p @i + 1` in one batch is not sent; `INSERT` computes a column that is not
persisted, so its error comes earlier; message 2724 with severity 0 is not sent; a range also matches
letters outside ASCII in varchar text with a UTF-8 collation; 3621 does not follow
2812 in a trigger; `sp_unbindrule` is missing.

## System procedures, application locks and the session context

- `sp_help`, `sp_helptext`, `sp_helpindex`, `sp_helpconstraint`, `sp_helpstats`,
  `sp_helptrigger` and `sp_recompile` are T-SQL scripts of this project, written
  from measured results. Their messages have other line numbers.
- A procedure that reads the catalog runs in the database that its name gives,
  as in `EXEC tempdb..sp_help '#t'`. Inside a transaction this gives 50000.
- `OBJECT_ID('#t')` is NULL outside tempdb. `OBJECT_ID('tempdb..#t')` finds it.
- The text of a module is the whole batch, with the last semicolon, comments and
  spaces.
- `EXEC ... WITH RECOMPILE` works, also together with `RESULT SETS`.
- `EXEC('...' + @n)` joins strings and variables of any type, and a NULL adds
  nothing. Other expressions give 102, as on the server.
- `@@NESTLEVEL` counts the text of `EXEC(...)` as one level and `sp_executesql`
  as two.
- `SESSION_CONTEXT` returns a `sql_variant` with the type of the value, its keys
  are case-sensitive, and a read-only key cannot change.
- Application locks belong to a principal, their names are case-sensitive, a
  weaker request does not lower the mode, and a rollback to a savepoint releases
  the later ones. The procedures return -999 and go on after an error.

Known differences: `sp_depends` and `sys.sql_dependencies` have no rows for
columns; `sys.dm_sql_referenced_entities`, `sp_autostats`, `sp_procoption`,
`sp_indexoption`, `sp_helpsort`, `sp_bindefault`, `sp_changeobjectowner` and
`sp_estimate_data_compression_savings` are missing;
`tempdb.sys.indexes` does not list the indexes of temporary tables; `sp_help`
shows the base type of an alias type and no columns of a table function; `NOT
FOR REPLICATION` of a foreign key is not stored; `sp_table_privileges` lists only
explicit permissions; `sys.messages` has no texts.

## WITH, parentheses and empty statements

Measured on SQL Server 2022.

- A `WITH` that starts a CTE needs a semicolon before it. The error is 319 after
  a table that could take hints, 336 after a name, 155, 102 or 156 in other places.
- `BEGIN ; END` and `IF condition ;` have no statement and give 102. A CTE whose
  query has no clause at all, as in `WITH c AS (SELECT 1 a) SELECT 1`, gives 422.
- A query in parentheses at the level of a statement cannot have `ORDER BY` or
  `FOR`. `INSERT t (SELECT ...)` without a list of columns gives 156.

Known differences: `EXEC @r = p WITH`, statistics, `CREATE USER` and
`CREATE SCHEMA` before a CTE give another number of the same group.

## Writes to views, before the batch runs

- A write that a view, a derived table or a CTE cannot take stops the whole
  batch: 4406, 4405, 4418, 4420, 4421, and for set operations 4403, 4406, 4426,
  4436 and 4442. A module with such a statement can be created if the target is a
  view, and cannot if it is a derived table or a CTE.
- An `INSTEAD OF` trigger on the target switches the check off.

Known differences: a derived table as the target of `UPDATE` in a module, a
`MERGE` through a view, and views over `UNION ALL` that the server can update.

## Names of columns and objects

- Every unnamed column of a derived table or a CTE gives its own 8155, also when
  `INSERT ... SELECT` reads it. Errors of other relations of the same query are
  not added yet.
- `PARSENAME`, `OBJECT_ID`, `TYPE_ID` and `COL_LENGTH` keep all blanks of a name.
  A blank outside brackets makes the name invalid, a blank at the end does not
  matter in a comparison.
- `SELECT DISTINCT` over a unique key never needs another column of the index
  that gives the order.

## Values of sql_variant, text and 0.

- `ISNULL` and `SELECT @v = column` pack the value with the type of the column.
  Values that `SELECT @s = CONCAT(@s, column)` reads keep that type as well, so
  money has two decimals.
- `DATALENGTH` of `text` counts the bytes of its code page.
- `0.` is `0.0` with the type `decimal(1,1)`. `1.` has no decimals.
- `INFORMATION_SCHEMA` has the columns, types and schemas of the server.
  `ROUTINE_COLUMNS` has no rows, and parameters show the base type of an alias type.

A function that runs for a long time inside a single statement looks at the same
limit of 50 ms as the statement, because SQLite does not count its work.

## Alias types in the catalog

Measured on SQL Server 2022. A column keeps the `user_type_id` of its
alias type or of `sysname`. A plain column reference, ISNULL, MIN and MAX
pass it on, like a parameter in an inline function, to a view, a table function, SELECT INTO, a computed column and
the described result set. Any other expression has the base type.

DROP TYPE fails with 3732 while a column, a parameter or a result has the
type. The error names the object with the lowest id.
A temporary table cannot have an alias type of the database (2715).

A computed column takes NULL when its expression can be NULL. A sum of two
columns can be, because it can overflow.

Known differences:

- The columns of a table type are not in `sys.columns`, so 3732 names
  another object when a table type uses the alias.
- A parameter that is declared as `sysname` is shown as `nvarchar`.
- A cursor parameter is shown as `nvarchar(max)`, not as `int`.
- A computed column over NEWID() does not take NULL here.
- SELECT INTO keeps NOT NULL of a persisted computed column.
- A type that is created in a batch can be used in the same batch.
  The server refuses that with 2715.

## Conversions of datetimeoffset, small floats and SET PARSEONLY

CONVERT from datetimeoffset to another date type takes style 0, which
gives the local time, and style 1, which gives UTC. Every other style is
error 9809. Text with an offset is error 9807 for the styles 9, 100, 109
and 130 and error 241 for other styles that do not fit.

A float literal or a text below 2.2250738585072014E-308 is zero. A
calculated value of that size stays. The server also sends message 337 for
the literal, which is not sent here.

SET PARSEONLY acts while the batch is parsed. The last one in the batch,
also inside IF, decides whether the whole batch runs. Inside EXEC it lasts
for that text only. In a procedure or a function it is error 1059. After a
batch with a syntax error the setting of that batch is lost here.

HASHBYTES still has MD4. MD2 is NULL. `@@PROCID` of an ad hoc batch is 0
here and a changing number on the server.

## Writes of a database on disk and attentions

A database on disk hands autocommit writes to a shared writer while more
than one connection is open. That thread has its own connection. It did not
know DATEFIRST, DATEFORMAT, the language, ANSI_WARNINGS,
NUMERIC_ROUNDABORT, CONTEXT_INFO, SESSION_CONTEXT, @@SPID, the clock of the
statement or user functions. Such writes stored wrong values without an
error. The writer now takes only statements whose functions are on a list
of functions that depend on nothing but their arguments, and only with the
default settings (`shared_writer.rs`). `disk_writes_test.rs` compares the
rows on disk with the rows in memory.

An attention stops a statement whose time is spent inside a function. The
function reads the cancel flag of the session, because SQLite forgets an
interrupt that comes between two statements. An error that a search of the
catalog gives because of the attention is not sent
(`cancel_function_test.rs`).

The thread that reads from the client cannot see an attention while it runs a
statement. A SELECT of one table that was not finished after 50 ms ran again
on this thread without a limit, and other connections of the thread waited for
it. Now only a SELECT without tables, subqueries and user functions runs there
outside the compiled path (`concurrency_test.rs`).

## Aggregates over parameters and outer columns

Measured on SQL Server 2022 (sets q123 and q124).

- An aggregate over a parameter of an inline function belongs to the body of
  the function. With `APPLY f(t.a)` SQLite gave it to the calling query. That
  was an error, and `(SELECT m FROM f(t.a))` lost rows without one.
- An aggregate names columns of one query only (8124). On the right side of
  APPLY it cannot name those of the left side alone (4101). An aggregate that
  belongs to an outer query must stand where that query allows one: 147 in
  WHERE, 1015 in ON, 157 in SET. Aggregates with OVER have none of these rules.
- The separator of STRING_AGG is a literal, an expression of literals without
  CAST, or a variable (8733).

Known differences:

- An aggregate that belongs to an outer query without GROUP BY makes that query
  an aggregate query. The server then refuses its other columns (8120). Here it
  gives one row.
- `HAVING EXISTS(SELECT 1 FROM b WHERE b.x = MAX(q.x))` is an error here.
- A failed `INSERT ... SELECT` can use more identity values on the server, when
  its plan stores or sorts the source rows before it numbers them. This happens
  with functions that read the written table. Later identity values then differ.

## Aliases of sources, and identity values of failed triggers

Measured on SQL Server 2022 (set q125).

- `FROM t CROSS APPLY (SELECT ... FROM f(t.id) t) z`: the argument names the
  outer `t`. A multi-statement function, and any source on the right side of
  APPLY, is a `json_each` in SQLite, and that one has columns such as `id`,
  `value`, `key`, `type` and `path` itself. So the argument read the source
  and not the outer table, and the source was empty without an error. A source
  with the alias of an outer table now has another name in SQL.
- The identity values that a trigger used stay used when a later statement of
  the trigger fails, and also those of the statement that fired it.

## `@@ERROR` and row counts after an error in TRY

Measured on SQL Server 2022 (sets q126 and q127).

- The number of an error that ended a trigger is in `@@ERROR` for the first
  statement of CATCH only, as with any other error. It lasted one statement
  more.
- A SELECT that fails in TRY after it sent its columns reports 0 rows, also
  when rows were sent. So does a write that fails with 3930 in TRY. With
  NOCOUNT ON there is no count.

## Which of two broken rules a write reports

Measured on SQL Server 2022 (set q128).

- `INSERT ... SELECT` checks the references of a table to itself after all
  rows. A row that breaks CHECK, NOT NULL or a key is reported before an
  earlier row that has no parent. References to other tables are checked with
  each row.
- MERGE with one source row that breaks NOT NULL and another that breaks CHECK
  reports either 515 or 547 on the server. The same rows give another error if
  only ON or WHEN NOT MATCHED BY SOURCE changes, so this depends on the plan.
  PocketTSQL reports 515. In both cases nothing is stored.
- A scalar function whose body names an object or column that does not exist: the
  function can be created, and error 208, 207 or 4121 comes when it runs. `TRY` in
  the calling batch catches it, `XACT_STATE()` is 1 and the batch continues. At
  compatibility level 150+ with `TSQL_SCALAR_UDF_INLINING` enabled, PocketTSQL
  now runs the SQL Server 2019+ Froid scalar UDF inlining pre-pass
  (`session/froid.rs`) before `COLS` for inlineable scalar UDFs (single final
  top-level `RETURN`, no `WHILE`, table variable, cursor, `EXEC`, `TRY`/`CATCH`,
  `WITH EXECUTE AS`, or non-inlineable intrinsics), emitting the uncatchable
  pre-pass `208`/`207`/`4121`/`4413` error(s) before falling back to scalar
  execution and caching nested-UDF inlining failures per catalog epoch. All 83
  Froid cases in `function_errors.jsonl` (and all 3 in `broken_views.jsonl`)
  now match SQL Server 2022; only 1 non-Froid case remains in
  `function_errors.jsonl` (constant-argument recursive `UPDATE ... WHERE a=77`
  hitting error 217 before filtering).
- A group of texts that differ only in case shows one of them. Which one can
  change from run to run in PocketTSQL, and SQL Server does not define it.

## Functions that a SELECT calls often

A SELECT calls a scalar or multi-statement function once for the same
arguments and keeps up to 8 MB of results until it ends. The results are the
same, because all rows read the same data. A function that reads the time,
NEWID, RAND or CRYPT_GEN_RANDOM, also through a view, runs for each row.
Writes keep nothing.

## Columns that nothing reads

SQL Server does not compute a column of a derived table, function or APPLY that
the statement does not read, so `10/x` gives no error there. The rows of an
APPLY pass through JSON here. The binder leaves out the columns that the
finished statement does not read, also in a query with TOP, GROUP BY or UNION
ALL inside the APPLY, and in the source of a write. The star of
`EXISTS (SELECT * ...)` reads no column, and needs no table.

The columns of an APPLY that has no `FROM` are computed where the statement
reads them, so a row that `WHERE` removes gives no error:
`SELECT a.i, c.v FROM a CROSS APPLY (SELECT 1/a.n v) c WHERE a.n<>0`.

SQL Server also computes the select list after `ORDER BY`, `TOP`, `OFFSET` and
`SET ROWCOUNT` if the keys of the order are plain columns. `SELECT TOP 2 i, 1/n
FROM a ORDER BY n DESC` gives two rows although a later row has `n` 0, and
without `TOP` the rows before that one come before the error. The binder
(`binder/late.rs`, `binder/from.rs`, `binder/unread.rs`) puts such expressions
in a query around the sorted one. This holds for `WITH TIES`, `PERCENT`, views,
derived tables, inline functions, `INSERT ... SELECT`, cursors, single-row
`UNION ALL` in `APPLY`, `TOP`+`ORDER BY` in `APPLY`, and single-column
aggregate-only `APPLY` (`MAX(10/x)`). A key that is computed, `DISTINCT` and
`GROUP BY` compute the expression for every row, and so does an unfiltered
`FULL JOIN`. Another outer join computes it only for rows with a match. Unread
columns of non-recursive CTEs, derived tables, inline functions (including
`TOP` with outer references), and `APPLY` (including aggregate-only queries)
are pruned without evaluating unread expressions, while `DISTINCT` keeps its
deduplication columns. Over 700 recorded answers cover these rules
(`late_columns.jsonl`).

These plan-heuristic / unordered differences are left, and need an expression
that fails for some row:

- With a `WHERE` clause the server decides by the number of rows that it
  expects (CBO histogram estimate). For a table with 5 rows and one zero,
  `SELECT TOP 2 i, 1/n FROM a WHERE k<99 ORDER BY n DESC` gives rows, and the
  same query with `k<9`, `i>0` or without `TOP` gives 8134. Here the expression
  always waits.
- `APPLY` with `DISTINCT` evaluates its deduplication expression on the server
  even for rows filtered by an outer `WHERE`.
- `TOP 2 ... LEFT JOIN (SELECT id, dbo.s(x) z FROM a)` gives the error of a row
  that is not returned on the server for a non-inlineable UDF, while `TOP 1 ...
  ORDER BY b.x` or `10/x` does not. PocketTSQL returns the rows in both cases.
- `CROSS APPLY` with `WHERE b.id<>2 ORDER BY b.id DESC` gives the error of the
  row that `WHERE` leaves out on the server (plan join order). With `OUTER APPLY`
  the server does not.
- An error can come before or after the rows that precede it when no outer sort
  boundary enforces streaming order.

A write does not compute a computed column that is not `PERSISTED`, unless an
index, `OUTPUT` or a trigger reads it. `INSERT q VALUES(0)` is valid for
`d AS 10/i`, and only a query that reads `d` gives 8134. Writes that read
computed columns from the same table or another table (`INSERT ... SELECT`,
`UPDATE`, `UPDATE ... FROM`, CTE `UPDATE`, and `MERGE`) separate reading from
writing and check qualifiers so writing new rows never evaluates unindexed
non-persisted computed columns (`computed_columns.jsonl`: 56/56 exact matches,
0 differences). A trigger that reads the column fails before it runs; on the
server it fails at the query that reads it, after the column names. An index
that only has the column in `INCLUDE` does not check its values here. `CHECK`
on such a column gives 1764.

## hierarchyid

A value is stored and sent as the bytes of SQL Server, and is compared byte by
byte. `crates/pockettsql-types/src/hierarchy.rs` describes the code of a node.
More than 1,800 recorded answers cover the conversions, methods and errors:

- An invalid text gives 6522 with the .NET message. The batch and the
  transaction go on. The state is 2, and 1 for a text that a write converts.
- A binary value is refused at once only if its last byte is zero. Other
  damaged values can be stored and compared, and fail in the methods.
- The names of methods are case-sensitive (6506), a missing argument is 174,
  and a method without parentheses is 6592.
- FOR JSON and FOR XML show the text, and `JSON_OBJECT` an empty XML element.
- A value that an earlier version stored as text is still read.

Known differences, only for damaged binary values: the list of .NET methods in
the message can be shorter or longer (`0x50.ToString()`), and
`GetAncestor` can return a node where the server finds the damage.

## geometry and geography

A value is stored and sent as the bytes of SQL Server (`MS-SSCLRT`), and
`crates/pockettsql-types/src/spatial` reads and writes them, WKT, WKB and GML.
More than 4,000 recorded answers cover the conversions, methods and errors:

- An invalid text gives 6522 with state 1 and the .NET message with its list of
  methods. `TRY_CAST` gives NULL. Earlier versions kept any text.
- An invalid figure is a value: `STIsValid` is 0, `IsValidDetailed` gives the
  reason, and most methods give 6522 (24144).
- The names of methods and properties are case-sensitive: 6506 and 6592.
- The types have no order: 249 (ORDER BY, GROUP BY, PARTITION BY), 421, 5335,
  403, 6210 with 8117, 1978, and 1919 for a constraint. FOR XML gives 6865 and
  FOR JSON 13604.
- `SET @g.STSrid = 4326` and `UPDATE t SET g.STSrid = 4326` change a value. On
  NULL they give 5302.
- `sys.spatial_reference_systems` has the 393 rows of the server.
- A value that an earlier version stored as text is still read.

Known differences, all of them in computed coordinates and measures:

- The server snaps the coordinates of set operations, centroids and envelopes
  to an internal grid. A computed point differs by at most 1e-13 of the size
  of the figure: `STCentroid` of `POLYGON((0 0,4 0,4 4,0 4,0 0))` is
  `POINT (2.0000000000000071 2.0000000000000071)` there and `POINT (2 2)` here.
  With this grid a line that only touches the corner of an area can miss it:
  `LINESTRING(0 4,4 0)` and `POLYGON((1 1,2 1,2 2,1 2,1 1))` have the common
  point `2 2`, and `STIntersects` is 0 on the server and 1 here.
- The server approximates lengths, distances and areas on the ellipsoid. The
  largest difference in the recorded answers is 1.5e-7 of the value:
  `STDistance` of `POINT(1 2)` and `POINT(4 6)` is 553706.634018756 there and
  553706.633960462 here, and Vincenty's formula gives 553706.633946.
- `STBuffer` has other vertices, and a hole that `ReorientObject` turns, the
  parts of `MakeValid` and the arcs of `STBoundary` can start at another point.

## JSON

Measured with SQL Server 2022, about 12,500 answers: the functions, the
constructors, `OPENJSON`, `FOR JSON`, broken texts and broken paths.

- The reader goes through the text only as far as it needs to. Error 13609
  names the character where it stops and the position. It says `.` at the end
  of the text. What follows the value that the path names is not checked, so
  `JSON_VALUE('{"a":1 "b":2}','$.a')` is 1.
- A JSON text and a path that are constants are checked before the batch runs,
  also in a branch that does not run. With a variable, the error comes from the
  statement, after its columns, and `CATCH` can handle it.
- `FOR JSON` and the JSON functions write the result of a JSON function as
  JSON. The server keeps that mark through few expressions. The mark of
  `JSON_QUERY` over a text without `max` belongs to its type, so every value of
  a `CASE`, `COALESCE` or `UNION` with it is written without quotes, also `x`.
- `OPENJSON … WITH` converts every column of each row that is read, also a
  column that the query does not name. Errors of base64 are 13612 and 13613.
- A `sql_variant` is written by its base type. `FOR JSON` writes a number, and
  the constructors write it as a string.
- `INSERT … SELECT`, `SELECT … INTO` and cursors refuse `FOR JSON` (13602) and
  `FOR XML` (6819), an assignment refuses both with 6819 state 3, and a query
  with a set operator inside another one gives 1086. The whole batch does not run.
  Earlier versions ignored the clause and wrote the rows.
- The types `json` and `vector` are unknown before SQL Server 2025 (2715, 243).
  Only a server with `--sql-version 2025` or Azure SQL has them.

- Errors that a statement finds in a JSON text or path (13607 to 13609, 13611
  to 13613, 13621 to 13625, 13638) doom the transaction.

Known differences:

- The rows of a `UNION` without `ALL` can have another order, for example
  `[{"k":[1]},{}]` there and `[{},{"k":[1]}]` here. The query has no `ORDER BY`.

## Triggers that call each other

A trigger does not run for its own writes, also not for those of a procedure
or a text that it runs. If another trigger comes between, it runs again, until
the 32nd level gives error 217. Earlier versions never ran a trigger again
that was still active, so two triggers that call each other ended too early.
An INSTEAD OF trigger that a trigger of another table would run again gives
error 570. With `ALTER DATABASE ... SET RECURSIVE_TRIGGERS ON` an AFTER trigger
also runs for its own writes, up to the same limit. When `CATCH` handles error 217
of triggers, SQL Server also sends a row count of 0 for the failed statement.

The warning 8153 can be missing for an aggregate in an APPLY that nothing
reads. SQL Server computes such an aggregate in some plans.

## Options of a database

Measured with about 1,050 answers: `ALTER DATABASE ... SET`, `sys.databases`,
`DATABASEPROPERTYEX`, `DATABASEPROPERTY`, scoped configurations, names, and
writes to a read-only database. All 1,065 recorded answers in
`crates/pockettsql-engine/tests/recorded/database_options.jsonl` match SQL Server
2022 with 0 differences:

- `ALTER DATABASE CURRENT SET QUERY_STORE ON WITH NO_WAIT` and `... OFF WITH
  ROLLBACK IMMEDIATE` (and `ACCELERATED_DATABASE_RECOVERY`): parser recovery
  now synchronizes at `WITH` (emitting error 319) and rejects bare identifiers
  after `ROLLBACK`/`COMMIT` without `TRAN`/`TRANSACTION` (emitting error 102),
  matching SQL Server 2022's full multi-error sequence (`k8.flag`).
- `ALTER SCHEMA ss TRANSFER t2` requires a semicolon, block terminator (`END`/`ELSE`),
  or batch boundary after the transferred object name (matching both `SELECT @@ERROR`
  syntax errors and `BEGIN TRY ... END TRY` recovery).
- A database is one file of SQLite. `MODIFY FILEGROUP ... DEFAULT` on an empty
  filegroup, `REMOVE FILE` / `MODIFY FILE` for unknown logical file names, and
  `ADD FILE` without `FILENAME` report errors 5050, 5009, 5041 and 1036 as on
  the server; valid multi-file layouts have no separate physical files.
- `SINGLE_USER` rejects additional sessions opening or switching into the database
  with error 924, and `RESTRICTED_USER` rejects non-admin logins with error 916.
- `SELECT` in a snapshot transaction of a database without this option gives
  3952 (matching the recorded answers; on the wire, SQL Server also sends column
  metadata before the error).

## Extended properties

Measured with 356 answers for all levels and value types. Differences:

- `OBJECT_NAME(major_id)` for a property of a schema or a principal reads a
  number of another kind. The result depends on the object numbers.

## Binary keys and foreign keys

Values of `varbinary` that differ only in zeros at the end are equal in
comparisons, `DISTINCT`, set operators, groups, unique keys and foreign keys.
A child row can refer to `0x01` with `0x0100`. A cascade writes the value of the
parent. All 278 recorded answers of foreign keys are the same.

## Change tracking

Measured with about 510 answers: `CHANGETABLE(CHANGES)` and
`CHANGETABLE(VERSION)`, all key types, column masks, contexts, transactions,
`TRUNCATE TABLE` and changed keys. All answers are the same. A transaction gets
its version when it commits. The cleanup task does not run, so
`CHANGE_RETENTION` never removes a change.

## Change data capture

The rules come from 643 recorded answers of the server. `change_data_capture.jsonl` keeps them as a test.

The server has an agent that reads the transaction log some seconds after a COMMIT. PocketTSQL has no log
of that kind. The COMMIT itself writes the change tables, so `sp_cdc_scan` has nothing to do. The
differences that follow from this:

- The rows are in `cdc.X_CT` at once. `sys.fn_cdc_get_max_lsn()` has a value right after
  `sp_cdc_enable_db`. The server gives NULL until the first scan.
- `cdc.lsn_time_mapping` has a row for each captured transaction and for each new capture instance.
- `DROP TABLE` of a source table removes its capture instances. The server keeps them until the next scan:
  `DROP TABLE t SELECT capture_instance FROM cdc.change_tables` still shows `dbo_t`, and after
  `EXEC sys.sp_cdc_scan` it does not.
- Error 22022 (`SQLServerAgent is not currently running`) does not occur. The procedures that start and stop
  jobs do nothing.
- LSN values are small counters. Their order and their neighbours follow the server. Their distances do not.
- The internal procedures `cdc.sp_batchinsert_*`, `cdc.sp_ins_*` and the database trigger
  `tr_MScdc_ddl_event` do not exist.

One transaction has one `__$start_lsn`, and one changed row has one `__$seqval`. An UPDATE that changes a
key writes a delete and an insert when it can reach more than one row. The server decides this in the query
plan. PocketTSQL looks at the conditions: an UPDATE with a constant for each column of a unique key writes
one row. The order of rows of an UPDATE with a join follows the plan too:
`UPDATE x SET v=y.n FROM t x JOIN (VALUES(66,5),(6,6)) y(k,n) ON x.k=y.k` logs key 66 before key 6 on the
server and key 6 before key 66 here.

A database file of an older version keeps its change tables as `X_CT_old`, and the capture is off. The old
tables had one LSN for each row, so the two cannot be mixed.

A foreign key with a cascading action and an INSTEAD OF trigger for the same kind of write exclude each other
(errors 2113 and 1787). `SET NULL` and `SET DEFAULT` count as an UPDATE, also when the parent row is deleted.

## User default schemas, module EXECUTE AS, and metadata visibility

Measured against SQL Server 2022 and recorded as regression suites:

- **User default schemas** (`user_default_schemas.jsonl`, 164 batches, 0 differences): unqualified names in
  a batch of a user whose default schema is not `dbo` resolve in that default schema first and then in `dbo`,
  new objects are created in the default schema (raising 2797 if it does not exist), `DECLARE` resolves
  alias and table types in the default schema, `sp_rename` and `DISABLE TRIGGER` follow the default schema,
  3-part column qualifiers reject mismatched schemas with 4104, and modules created without a schema bind
  their body against their catalog schema.
- **Module `WITH EXECUTE AS`, dynamic SQL scoping, and DDL permissions** (`module_execution_context.jsonl`,
  189 batches, 0 differences): procedures, scalar/table UDFs, DML triggers, and DDL triggers run under their
  `WITH EXECUTE AS` principal (`USER`, `SELF`, `OWNER`, `CALLER`), scalar UDFs with `EXECUTE AS` are not
  inlined, `EXEC('...')` opens its own user scope while `sp_executesql` shares the caller's scope, ownership
  chaining compares schema owners (`principal_id`), `EXECUTE AS 'guest'` without `CONNECT` raises 916,
  duplicate `EXECUTE AS` raises 102, and unauthorized DDL raises SQL Server 2022 error numbers/states
  (262/18 for procedure/view/function/default/rule, 262/1 for table/type/synonym, 2104 for triggers,
  15247 for sequences and schemas plus 2759 for schemas, 15151 for `DROP SCHEMA`, 1088/12 for statistics).
  `CREATE DEFAULT` and `CREATE RULE` are batch-only (error 111), check
  permissions first, persist in `__sys_modules` (`type` `'D'`/`'R'`), enforce
  error 3716 when dropping a bound default or rule, expose bound module IDs on
  `sys.columns`, and support column binding/unbinding via
  `sp_bindefault`/`sp_unbindefault` and `sp_bindrule`/`sp_unbindrule` (alias
  UDDT binding is not yet supported).
- **Metadata visibility** (`metadata_visibility.jsonl`, 1,232 batches across 22 permission states, 1,191 exact
  matches): restricted principals only see objects, child objects (constraints/triggers via parent), user
  types, and database principals they own or hold non-denied permissions on; `sys.sql_modules.definition`,
  `OBJECT_DEFINITION`, `sp_helptext`, and default/check constraint definitions require `VIEW DEFINITION`,
  `ALTER`, `CONTROL`, schema ownership, or `db_ddladmin`/`db_owner`. User tables allocate `object_id`s from
  `100001` (`sqlite_sequence` base `100000`, keeping synthetic PK/UQ and DEFAULT IDs disjoint within 32-bit
  `INT` and preserving existing IDs on reopened databases), matching SQL Server 2022 `WHERE object_id > 100`
  1:1 across all user-object-only states. The 41 remaining recorded `null` differences are non-visibility
  engine boundaries: `EXEC sp_help 't'` includes wall-clock `Created_datetime` (11 states), `WHERE object_id > 100`
  differs only where SQL Server exposes internal Service Broker `queue_messages_*`, table-type `TT_*`, or
  internal ledger/system tables (8 states), and `sp_tables` on SQL Server includes internal Extended Events
  tables `sys.trace_xe_action_map` and `sys.trace_xe_event_map` (22 states).
- **System catalog views** (`system_catalog_views.jsonl`, 187 SQL Server 2022 `sys.*` and `INFORMATION_SCHEMA.*`
  views, 0 differences): column names, order, SQL types, lengths/precisions/scales, and nullability match
  SQL Server 2022 1:1. Six PocketTSQL compatibility/legacy views (`sys.sp_databases_view`,
  `sys.sp_tables_view`, `sys.spt_columns_view_managed`, `sys.syspolicy_configuration`,
  `sys.syspolicy_system_health_state`, `sys.dm_exec_cursors`) remain outside this list for existing tests.

## Global temporary tables and cross-database transactions

A `##` table that a transaction creates or changes belongs to its session until
`COMMIT`. `ROLLBACK` brings the earlier table back. Another session sees the state
before the transaction and does not wait. Two sessions at the same time were not
compared with the server.
Names such as `tempdb..#t` and `other.dbo.#t` name the temporary table, with
compile-time message 2701 sent before the batch's statements run, as on the
server. Cross-database DDL/DML (including `tempdb..kperm`, `SELECT ... INTO` across
databases, `USE other_db` inside an open transaction, savepoints, `XACT_ABORT`, and
disconnect rollback) coordinates per-database SQLite connections and savepoints
atomically across all participating databases in memory and on disk, with zero
overhead on single-database transactions. Differences in 163 recorded answers:

- Deferred resolution of a temporary table that does not yet exist at batch
  compile time can send an extra copy of message 2701 on the server.

## Views and functions over a changed table

A view or an inline function whose table or column is gone gives the error of its
own text, with its name and line, and then error 4413. Multiple missing columns
in one query are reported in SQL Server clause order (`WHERE` before `SELECT`),
with each error located at its line inside the module. With `XACT_ABORT ON` the
server stops after the first error, and 4413 does not come. `SELECT *` in a view
keeps the columns that the table had when the view was created, by their place.
After `DROP COLUMN` the view gives error 4502 if the table has fewer columns, and
`sp_refreshview` or `sp_refreshsqlmodule` reads the columns again. Differences in
495 recorded answers:

- Object ids have other values (2 recorded queries in `broken_views.jsonl`; all
  3 Froid scalar UDF pre-pass cases now match SQL Server 2022).

## Conditions that are known before a statement runs

`WHERE 1=0 AND 1/x=1` gives no error, because a side that decides the result
replaces the other one. This is also true for `OR`, `ON`, `HAVING`, `CASE`,
`EXISTS (SELECT 1)`, constant `CAST`/`CONVERT` and functions such as `LEN('a')`,
but not for `UPPER` or `GETDATE()`. A name that does not exist gives its error
also in a side that nothing evaluates, and invalid 3-part alias column references
(such as `u.t.k`) are rejected with error 207.

A user function in a condition runs after the other parts of `AND` and `OR`,
wherever it stands. For some conditions the server runs it first. With
`dbo.h(a)` that fails for one row, `dbo.h(a)=1 AND s LIKE '2%'` and
`dbo.h(a)=1 OR NOT(k=2 AND s='2')` give error 8134 on the server, and
`dbo.h(a)=1 AND k=2` does not. PocketTSQL returns the rows in all of them. The
order comes from the cost that the server gives to each part of its plan.

Constants of two types follow the rules of a comparison: `'1' IN (1)` and
`1 IN (1.0)` are true, and `'a'='A'` follows the collation of the database.
`IS DISTINCT FROM` converts its values as `=` does. A `CASE` or `IIF` whose
condition is known has the nullability of the chosen value (including exact
decimal comparisons such as `CASE WHEN 1 IN (1.0) THEN 1 ELSE n END`). If that
value must be converted, all values count. Measured with 203 batches; all match.
