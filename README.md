# pockettsql

**pockettsql** is a standalone, SQLite-backed SQL Server (T-SQL + MS-TDS 7.4 / 8.0) compatible database engine and runtime written in Rust, supporting configurable SQL Server version profiles (`2016`, `2017`, `2019`, `2022`, `2025`, `azure`) and per-database `COMPATIBILITY_LEVEL` (`100`–`170`).

It provides:
1. **An embeddable Rust execution engine** (`pockettsql-engine`) with zero network dependencies for in-memory or file-backed T-SQL execution.
2. **A standalone MS-TDS 7.4 / 8.0 TCP server** (`pockettsql-server`) compatible with standard SQL Server clients (`sqlcmd`, `Microsoft.Data.SqlClient`, EF Core, Dapper, `mssql`/`tedious`, `go-mssqldb`).
3. **A SQL Server → pockettsql migration toolkit** (`pockettsql-migrate`) supporting direct live MS-TDS multi-database extraction (`Disable`/`Require`/`Strict` TLS) and offline Microsoft DacFx `.bacpac` import (`model.xml` + `Data/*/*.BCP`).

## Architecture

See [ARCHITECTURE.md](ARCHITECTURE.md) for the crate layout, data model, and execution pipeline.

## Quick Start

```bash
# Build and run all unit & integration tests
cargo test --workspace

# Run the standalone TDS server (in-memory) with SQL Server version profile, HTTP /healthz, /readyz, /metrics, auth & JSON logs
cargo run -p pockettsql-server -- --host 127.0.0.1 --port 1433 --sql-version 2022 --health-port 8080 --sa-password TestPass123! --log-json --memory

# Production hardened startup example (strict TDS 8.0 TLS, sandboxed backup/bulk dirs, FULL sync, limits):
# cargo run -p pockettsql-server -- --host 0.0.0.0 --port 1433 --data-dir /data --backup-dir /backups --bulk-dir /bulk \
#   --sa-password "$MSSQL_SA_PASSWORD" --require-tds8 --tls-cert cert.pem --tls-key key.pem \
#   --synchronous full --max-connections 1024 --idle-timeout-secs 300 --query-timeout-secs 30 --health-port 8080

# Connect with Microsoft go-sqlcmd
sqlcmd -S 127.0.0.1,1433 -U sa -P TestPass123! -N disable -Q "SELECT @@VERSION, DB_NAME()"

# Migrate directly from a live SQL Server instance or offline .bacpac archive
cargo run -p pockettsql-migrate -- live --source "Server=127.0.0.1,1433;User Id=sa;Password=YourPass!;Encrypt=Require;TrustServerCertificate=True" --all-user-dbs --data-dir ./data --replace --verify --json
cargo run -p pockettsql-migrate -- bacpac --input ./backup.bacpac --db AppDb --data-dir ./data --replace --verify --json
cargo run -p pockettsql-migrate -- assess --input ./schema.sql --format text

# Run the .NET 10 compatibility test suite (Microsoft.Data.SqlClient, Dapper, EF Core 10)
cargo build --bin pockettsql-server
(cd tests/dotnet-compat && /usr/local/share/dotnet/dotnet test --verbosity normal)

# Build and run with Docker / differential oracle against SQL Server
docker build -t pockettsql:latest .
docker compose -f docker-compose.oracle.yml up -d
```

## Capabilities

- **MS-TDS 7.4 Protocol**: `PRELOGIN`, `LOGIN7` (packet size negotiation, password verification with `18456`, `CREATE/DROP LOGIN`, unknown-DB `4060`), `FEATUREEXTACK`, TDS-wrapped TLS 1.2/1.3 (`rustls`), multi-packet coalesced writes, **MARS** (`MultipleActiveResultSets=True` / MS-SMP `0x53` session multiplexing over plaintext and TLS), `SQL_BATCH`, `RPC` (`sp_executesql` + stored procedures with `OUTPUT`, `RETURNSTATUS`, and **`0xF3` Table-Valued Parameters**), `0xF1` **`xml`**, `0x62` **`sql_variant`** (`SSVARIANT`), `BULK_LOAD` (`SqlBulkCopy` / `INSERT BULK` with `COLMETADATA`, `ROW`, `NBCROW`, and unknown-length PLP), `ATTENTION` out-of-band query cancellation (`InterruptHandle` + cancel flag), `TRANSACTION_MANAGER`, and `RESETCONNECTION`.
- **Full T-SQL, Catalog & Platform Parity**: Multi-DB SQLite storage (`master.db`, `tempdb.db`, `model.db`, `msdb.db`, `{db}.db`), large PLP `NVARCHAR(MAX)` / `VARBINARY(MAX)` streaming, `IDENTITY(seed, increment)`, `ROWVERSION`, `UNIQUEIDENTIFIER`, `DECIMAL`, `BIT`, `CI_AS`, **TVPs** (`CREATE/DROP TYPE ... AS TABLE`, `READONLY`), **Multi-Statement TVFs** (`RETURNS @t TABLE`), **`INSTEAD OF` triggers** on tables and views, `@@NESTLEVEL` (max 32, error `217`), `GOTO`/labels, `WAITFOR DELAY`/`TIME`, `CREATE/DROP SYNONYM`, `TRUNCATE TABLE` (with FK error `4712`), `DBCC CHECKIDENT`, `UPDATE/DELETE TOP (n) [PERCENT]`, **Full-Text Search** (SQLite FTS5: `CREATE/DROP FULLTEXT CATALOG/INDEX`, `CONTAINS`, `FREETEXT`, `CONTAINSTABLE`, `FREETEXTTABLE`), **`xml` type + XPath** (`.value`/`.query`/`.exist`/`.nodes`, `sp_xml_preparedocument`/`removedocument`, `OPENXML`, `FOR XML RAW/AUTO/PATH` with `ROOT`/`ELEMENTS`/`XSINIL`/`TYPE`), **`hierarchyid`** (`Parse`, `ToString`, `GetLevel`, `IsDescendantOf`, `GetAncestor`, `GetReparentedValue`), **`sql_variant`** + `SQL_VARIANT_PROPERTY`, **Spatial `geometry`/`geography` + R\*Tree** (`STDistance`, `STArea`, `STLength`, `STContains`, `STIntersects`, `STWithin`, `STX`/`STY`/`Lat`/`Long`/`STSrid`, `CREATE SPATIAL INDEX`), **Service Broker** (`MESSAGE TYPE`, `CONTRACT`, `QUEUE`, `SERVICE`, `BEGIN DIALOG`, `SEND`, `RECEIVE`, `WAITFOR (RECEIVE ...)`, `END CONVERSATION`), **SQL Agent** (`msdb.dbo.sysjobs`/`sysjobsteps`/`sysschedules`/`sysjobschedules`/`sysjobhistory` + `sp_add_job`/`sp_add_jobstep`/`sp_add_schedule`/`sp_attach_schedule`/`sp_start_job`/`sp_delete_job`/`sp_help_job`), full `sys.*`/`INFORMATION_SCHEMA.*` views, and 15 system SPs (`sp_help`, `sp_helptext`, `sp_columns`, `sp_tables`, `sp_pkeys`, `sp_fkeys`, `sp_spaceused`, `sp_who`, `sp_who2`, `sp_addextendedproperty`/`update`/`drop`, `sp_refreshview`, `sp_recompile`, `sp_depends`).
- **Operations, Security Hardening & Verification**: Bounded `ParseCache` (512 entries), `SQLITE_BUSY` retry + `PRAGMA busy_timeout = 15000`, `BACKUP DATABASE ... TO DISK` + `RESTORE DATABASE ... FROM DISK [WITH REPLACE]` (via `PRAGMA quick_check` + SQLite Online Backup API), `--backup-dir`/`--bulk-dir`/`--disable-file-io` path sandboxing, **Argon2id** hashed logins (`__master_logins` & `sa_password`) + constant-time fallback, per-IP brute-force rate limiting, `--require-tls` / `--require-tds8` enforcement, non-loopback password guard, bounded `64 MiB` TDS reads (`DEFAULT_MAX_TDS_MESSAGE_BYTES`), chunked TDS result streaming (`TdsStreamWriter`), `--max-connections`, `--idle-timeout-secs`, `--query-timeout-secs`, `--synchronous full|normal`, periodic `TRUNCATE` WAL checkpointing + drain-to-zero shutdown, `GET /healthz`, `GET /readyz`, `GET /metrics` (Prometheus latency histograms & per-error-code counters), `--healthcheck` CLI probe, non-root `Dockerfile`, `.github/workflows/ci.yml`, `sp_cursoropen`/`sp_cursorprepexec`/`sp_cursorfetch`/`sp_cursoroption`/`sp_cursorclose`, 50K fuzz + live DoS tests (`fuzz_and_dos_test.rs`), `SIGKILL` crash-recovery + soak tests (`prod_hardening_test.rs`), and 4-version live SQL Server differential oracle (`2017`, `2019`, `2022`, `2025`).

## Workspace Crates

- `pockettsql-types` — Exact T-SQL type & value system (`SqlDecimal`, mixed-endian `Guid`, `CI_AS` collation, `SqlError`)
- `pockettsql-parser` — Hand-written T-SQL lexer (`logos`) + recursive-descent & Pratt AST parser
- `pockettsql-catalog` — Multi-DB SQLite instance (`master.db` + `{db}.db`), `__sys_*` metadata, `sys.*` / `INFORMATION_SCHEMA.*` views, SQLite UDFs & collations, `AppLock` registry
- `pockettsql-binder` — Type-aware binder, expression type inference, and SQLite lowering
- `pockettsql-planner` — PostgreSQL-inspired Cost-Based Query Planner (`analyze.c`/`selfuncs.c` statistics & histograms, `equivclass.c`, `prepjointree.c` pushdown, DP join search, `pathkeys`) + parallel Hash/Merge/Aggregate execution engine
- `pockettsql-engine` — Stateful session execution engine, procedural T-SQL VM, and built-in system procedures
- `pockettsql-tds` — MS-TDS 7.4 wire protocol framing, token encoders, `PRELOGIN`/`LOGIN7`/`SQL_BATCH`/`RPC`/`TRANSACTION_MANAGER`
- `pockettsql-server` — Standalone CLI binary and Tokio TCP server
- `pockettsql-migrate` — SQL Server → pockettsql migration & compatibility assessment toolkit (`live` MS-TDS extractor, offline DacFx `.bacpac` importer, and `assess` T-SQL/`.bacpac`/live analyzer)

## Compatibility Highlights (v0.16 – v0.20)

- **Multi-Version Profiles & Per-DB Compatibility Level**: Select server behavior with `--sql-version` (`2016`, `2017`, `2019`, `2022`, `2025`, `azure`) driving `@@VERSION`, `SERVERPROPERTY`, `DATABASEPROPERTYEX`, and `LOGINACK`, plus per-database `ALTER DATABASE ... SET COMPATIBILITY_LEVEL = 100..170` (`sys.databases.compatibility_level` and feature gates for `OPENJSON >= 130`, `STRING_SPLIT` ordinal / SQL 2022 functions `>= 160`, and SQL 2025 functions `>= 170`).
- **MS-TDS 8.0 (`Encrypt=Strict`)**: Direct TLS 1.2/1.3 handshake (`0x16` ClientHello peek) before `PRELOGIN`, `ENCRYPT_ON` negotiation, and `LOGINACK` TDS `8.0` (`0x08000000`) alongside full TDS `7.4` TLS-wrapped framing and MARS (`0x53`).
- **SQL Server 2022 (`160`) Features**: `IS [NOT] DISTINCT FROM`, `GREATEST`, `LEAST`, `DATE_BUCKET`, `GENERATE_SERIES`, `JSON_OBJECT`, `JSON_ARRAY`, `JSON_PATH_EXISTS`, and named `WINDOW w AS (...)` + `OVER w`.
- **SQL Server 2025 (`170`) Features**: `||` string concatenation, `CURRENT_DATE`, 2-argument `SUBSTRING(str, start)`, `REGEXP_LIKE` / `REGEXP_REPLACE` / `REGEXP_SUBSTR` / `REGEXP_INSTR` / `REGEXP_COUNT`, native `JSON` and `VECTOR(n)` column types + `VECTOR_DISTANCE` (`cosine`, `euclidean`, `dot`), and `JSON_OBJECTAGG` / `JSON_ARRAYAGG`.
- **Exact MSSQL Error Code, Severity, State & Verbatim Message Parity**: Top-level compile/syntax errors (`102`, `137`, `156`, `174`, `195`, `207`, `208`, `209`, `213`, `911`, `2705`, `2714`, `3701`, `3902`, `3903`) and `TRY/CATCH`-catchable runtime errors (`220`, `229`, `241`, `245`, `289`, `515`, `530`, `536`, `537`, `547`, `2601`, `2627`, `2628`, `2812`, `3623`, `8114`, `8115`, `8134`, `8152`, `8169`, `9834`, `10796`, `13609`), including compat-gated `2628` (`>= 150`) vs `8152` (`< 150`) truncation parity.
- **4-Version Live Docker Differential Oracle**: Verified verbatim with `0` failures against live Microsoft SQL Server **2017 (`140`: 243/243)**, **2019 (`150`: 243/243)**, **2022 (`160`: 251/251)**, and **2025 (`170`: 256/256)** plus `top_level_compile_and_syntax_error_parity` (10/10).
- **Multi-Collation Engine**: `SQL_Latin1_General_CP1_CI_AS`, `SQL_Latin1_General_CP1_CS_AS`, `Turkish_CI_AS`, `Turkish_CS_AS`, `Latin1_General_BIN2`, with explicit `COLLATE` precedence and column-level collation metadata.
- **Time Zones & `DATETIMEOFFSET`**: Full Windows time-zone DST resolution (`AT TIME ZONE`, `SWITCHOFFSET`, `TODATETIMEOFFSET`, `DATEPART(TZOFFSET, ...)`, `sys.time_zone_info`) with UTC comparison/sorting and ISO-8601 (`126`/`127`) conversion.
- **Temporal Tables & `BULK INSERT`**: `GENERATED ALWAYS AS ROW START/END`, `PERIOD FOR SYSTEM_TIME`, `WITH (SYSTEM_VERSIONING = ON)`, SQLite history triggers, `FOR SYSTEM_TIME` (`ALL`, `AS OF`, `BETWEEN`, `FROM ... TO`, `CONTAINED IN`), and `BULK INSERT ... FROM '...'` CSV loading.
- **`XML.modify()`, Enhanced FTS, Spatial Ops**: `XML.modify()` (`insert`, `replace value of`, `delete`, `sql:variable`) on variables and table columns; FTS5 `NEAR`, `FORMSOF(INFLECTIONAL, ...)`, `ISABOUT(... WEIGHT(...))`; polygon boolean/topological spatial methods (`STIntersection`, `STUnion`, `STDifference`, `STSymDifference`, `STEquals`, `STDisjoint`, `STTouches`, `STCrosses`, `STOverlaps`, `STNumGeometries`, `STGeometryN`, `STStartPoint`, `STEndPoint`, `STIsClosed`, `STIsSimple`, `STExteriorRing`).
- **Security (RBAC, DDM, RLS)**: `CREATE/DROP USER`, `CREATE/DROP ROLE`, `ALTER ROLE ADD/DROP MEMBER`, `GRANT/DENY/REVOKE`, `EXECUTE AS USER`/`REVERT`, `USER_NAME()`, `CURRENT_USER`, `IS_MEMBER`, `HAS_PERMS_BY_NAME`, Dynamic Data Masking (`default()`, `email()`, `partial()`, `random()`, `UNMASK`), and Row-Level Security (`CREATE/DROP SECURITY POLICY`).
- **Service Broker `ACTIVATION` & SQL Agent Scheduler**: Queue activation procedure dispatch on `SEND` with bounded reader concurrency, plus background `msdb` scheduled job execution recording `sysjobhistory`.
- **Tooling Introspection & Drivers**: `SERVERPROPERTY`, `DATABASEPROPERTYEX`, `OBJECTPROPERTY`, `OBJECTPROPERTYEX`, `INDEXPROPERTY`, `DB_ID`, extended `sys.*` catalog views, TDS `DONEINPROC`/`DONEPROC` RPC framing, and `sp_cursor*` server-side API cursors. Verified across **.NET 10** (`SqlClient` including `Encrypt=Strict` TDS 8.0, `Dapper`, `EF Core 10` + `IMigrator`), **Node.js** (`mssql`/`tedious`), **Go** (`go-mssqldb`), and `sqlcmd`.

## Production Hardening & Enterprise Wave (`v0.21` – `v0.30`)

- **Security & Auth**: Argon2id hashing (`$argon2id$`) for `CREATE LOGIN` and `--sa-password` (`subtle` constant-time fallback for legacy strings), per-IP sliding-window login brute-force throttling (`--max-login-failures-per-min`), non-loopback `--sa-password` startup guard (`--allow-insecure-no-password` to override), `--require-tls` / `--require-tds8`, and canonical path sandboxing (`--backup-dir`, `--bulk-dir`, `--disable-file-io`).
- **Limits, Streaming & Durability**: Bounded TDS message reads (`--max-message-mb`, header length `>= 8`), chunked `TdsStreamWriter` result-set streaming, `--max-connections`, `--handshake-timeout-secs`, `--idle-timeout-secs`, `--query-timeout-secs`, `--synchronous full|normal`, periodic WAL `TRUNCATE` checkpointing (`--wal-checkpoint-secs`), `RESTORE DATABASE ... FROM DISK [WITH REPLACE, STOPAT = '...']`, `/readyz` draining probe, `--healthcheck`, Prometheus latency histogram & `errors_by_code` metrics, and non-root `Dockerfile` + GitHub Actions CI.
- **Write Scalability & Logical Concurrency (`v0.26` – `v0.27`)**: Per-`(db, filegroup)` `WriteCoordinator` batching concurrent autocommit writes via microsecond group-commit (`--group-commit-us`, `SAVEPOINT` fault isolation), physical SQLite filegroup sharding (`CREATE TABLE ... ON <filegroup>` -> `{db}__fg_<fg>.db` + `sys.filegroups`), logical row/table `LockManager` with wait-for DFS deadlock detection (`Msg 1205`), `SET LOCK_TIMEOUT` (`Msg 1222`), `SnapshotManager` optimistic conflict detection (`Msg 3960` / `Msg 3952`), `ALLOW_SNAPSHOT_ISOLATION`, `READ_COMMITTED_SNAPSHOT`, `SNAPSHOT`, `REPEATABLE READ`, `SERIALIZABLE`, `READ UNCOMMITTED`, and `NOLOCK`/`UPDLOCK`/`XLOCK`/`HOLDLOCK` table hints.
- **Change Tracking, CDC, WAL PITR & Raft HA (`v0.28`)**: Change Tracking (`ALTER DATABASE ... SET CHANGE_TRACKING`, `ALTER TABLE ... ENABLE/DISABLE CHANGE_TRACKING`, `CHANGE_TRACKING_CURRENT_VERSION()`, `CHANGETABLE(CHANGES ...)`, `sys.change_tracking_databases`, `sys.change_tracking_tables`), Change Data Capture (`sys.sp_cdc_enable_db/disable_db/enable_table/disable_table`, `cdc.<ci>_CT`, `sys.fn_cdc_get_min_lsn`, `sys.fn_cdc_get_max_lsn`, `cdc.fn_cdc_get_all_changes_<ci>`, `cdc.change_tables`), append-only JSON-lines WAL archive (`--wal-archive-dir`) + `RESTORE DATABASE ... WITH STOPAT` PITR, and 3-node pure-Rust Raft HA cluster + read-only followers (`Msg 3906` write rejection, `--replication-port`, `--cluster-node-id`, `--cluster-peers`).
- **Enterprise Data & Identity Security (`v0.29` – `v0.30`)**: Pure-Rust **AES-256-GCM TDE** (`--tde-master-key`, `CREATE MASTER KEY`, `CREATE CERTIFICATE`, `CREATE/DROP DATABASE ENCRYPTION KEY`, `ALTER DATABASE ... SET ENCRYPTION ON|OFF`, `sys.dm_database_encryption_keys`, `MSQLTDE1` encrypted backup/restore with `Msg 33111`), **Always Encrypted** DDL/catalog (`CREATE/DROP COLUMN MASTER KEY`, `CREATE/DROP COLUMN ENCRYPTION KEY`, column `ENCRYPTED WITH (...)`, `sys.column_*`, TDS `FEATUREEXT 0x04` -> `FEATUREEXTACK 0x04`), and **Entra ID / OAuth2 JWT `FEDAUTH`** (`LOGIN7` `FEATUREEXT 0x02` HS256/RS256 validation via `--fedauth-issuer`, `--fedauth-audience`, `--fedauth-hs256-secret`, `--fedauth-rsa-pub-pem`).

## 1:1 SQL Server Compatibility & Production Release Wave (`v0.31` – `v0.35`)

- **Persistent Raft HA, InstallSnapshot & Full RPC/Bulk Replication (`v0.31`)**: Durable disk-backed Raft state (`current_term`, `voted_for`, `log`, `commit_index`) surviving node restarts, chunked `.db` `InstallSnapshot` RPC synchronization for lagging/new followers, `PacketType::Rpc` (`sp_executesql`, `sp_prepexec`, `sp_execute`) and `BULK_LOAD` routing through `WalArchiver` (`STOPAT` PITR) and Raft `ReplicationHook`, verified on a live 3-node `.NET 10` cluster.
- **Live Page-Level AES-256 TDE, End-to-End Always Encrypted & Entra ID `FEDAUTHINFO` + JWKS (`v0.32`)**: Page-level AES-256 encrypted `.db`/WAL storage via custom SQLite VFS, full MS-TDS `COLMETADATA` `CEK_TABLE` + `CryptoMetadata` (`0x04`) wire flow for `.NET 10` `Microsoft.Data.SqlClient` (`Column Encryption Setting=Enabled`, `DETERMINISTIC` & `RANDOMIZED`), and 2-step `FEDAUTHINFO` (`0xEE`) + `--fedauth-jwks-url` HTTP(S) JWKS key rotation with RS256/HS256 verification.
- **Concurrent Multi-Writer Transactions, Diagnostics & Enterprise Tail (`v0.33`)**: Parallel multi-session `BEGIN TRAN` staging deltas + atomic commit flush (`LockManager` row locks, `Msg 1205` / `Msg 3960`), `SET STATISTICS IO ON` / `TIME ON`, `SET SHOWPLAN_TEXT ON` / `SHOWPLAN_XML ON`, `sys.query_store_*` views, `BACKUP LOG` / `RESTORE LOG ... WITH STOPAT / NORECOVERY / RECOVERY`, automated Change Tracking / CDC retention cleanup, and `sp_addlinkedserver` + 4-part `[Server].[Db].[Schema].[Table]` TDS forwarding.
- **Live SQL Server Differential Oracle (`v0.34`)**: Expanded `crates/pockettsql-server/tests/corpus/` to 673 T-SQL & catalog scenarios across CTEs, window frames, `MERGE`, `APPLY`, `PIVOT`/`UNPIVOT`, `JSON`, `XML`, `SPATIAL`, `HIERARCHYID`, `TEMPORAL`, `COLLATION`, `DATETIMEOFFSET`, `TRY/CATCH`, exact error code/severity/state/message parity, `2017`/`2019`/`2022`/`2025` compat gates, `TVP`, `MSTVF`, triggers, CT/CDC, and snapshots — verified at 667/667 (0 diffs) against live Docker SQL Server 2022 (plus 6 SQL Server 2025-only compat 170 scenarios).
- **Final Release Verification Gate (`v0.35`)**: Bumped `/healthz` version to `0.35.0` and verified 0-warning `clippy`, release & debug builds, full Rust workspace tests (56/56), `.NET 10` (`SqlClient`, TDS 8.0 `Encrypt=Strict`, Always Encrypted, EF Core 10, Dapper, Raft HA — 18/18), `Node.js` (4/4), and `Go` (`go-mssqldb`).
- **High-Throughput Multi-Core Performance (`v0.36`)**: Eliminated hot-path lock contention and per-query allocations via 16-shard cache-line-aligned `EngineMetrics`, L1/L2 `RwLock` `SharedParseCache`, lazy atomic in-memory `DbQueryStore`, schema-versioned session catalog cache + `sp_executesql` parameter cache, `prepare_cached` + non-TDE `PRAGMA mmap_size = 268435456`, adaptive single-writer group-commit bypass in `WriteCoordinator`, cancellation-safe `BytesMut` TDS framing, and zero-`spawn_blocking` fast inline TDS execution (`/healthz` `0.36.0`). Measured local release throughput (11-core Apple Silicon):
  - **Go (`go-mssqldb`)**: Pinned `SELECT 1` **83,659 QPS** (16W) / **18,878 QPS** (1W); Pinned Table `sp_executesql` **65,257 QPS** (8 DBs, 16W) & **64,418 QPS** (1 DB, 16W); Pooled Table `SqlBatch` **61,088 QPS** (8W, 24.1× vs pre-v0.36).
  - **Node.js (`mssql`/`tedious`)**: 8-worker point `SELECT` **7,170 QPS**; 1-connection autocommit `INSERT` **2,591 QPS** (P50 `0.31 ms`, 7.1× vs pre-v0.36); multi-row `INSERT` **35,637 rows/s**; `13.50 MB` binary / `17.72 MB` idle RSS.
- **PostgreSQL-Inspired Cost-Based Query Planner & Parallel Execution (`v0.37`)**: Added `crates/pockettsql-planner` (`update_table_statistics` with deterministic 10K reservoir sampling, MCVs, singleton-adjusted NDV, 16-bucket equi-depth histograms in `__sys_table_stats`/`__sys_column_stats`, plus `ANALYZE`), `eqsel`/`scalarineqsel`/`eqjoinsel` selectivity estimation, transitive `EquivalenceSet` constant/join propagation, `prepjointree.c` derived-table predicate pushdown, `standard_join_search` DP join reordering (up to 10 `INNER` tables), `IndexSeek` vs `SeqScan`/`ParallelSeqScan` costing, `pathkeys` sort elision, `UPDATE STATISTICS`, `INNER HASH|MERGE|LOOP JOIN` & `OPTION (HASH|MERGE|LOOP JOIN, MAXDOP n, FORCE ORDER)`, CBO `SHOWPLAN_TEXT`/`SHOWPLAN_XML`, plus a pure-Rust parallel execution engine (`ParallelSeqScan` over disjoint WAL `_rowid_` chunks, parallel `HashJoin` with build min/max pushdown, mark/restore `MergeJoin`, 2-phase `ParallelHashAggregate`, and bounded `TopNHeapSort`) while bypassing single-table OLTP point reads in `O(1)` (`/healthz` `0.37.0`). Measured local release throughput (Apple Silicon):
  - **5K × 5K Unindexed `INNER JOIN`**: `HASH JOIN` **10.47 ms** vs `LOOP JOIN` **4,751.21 ms** (**453.8× speedup**).
  - **50K × 50K Unindexed `INNER HASH JOIN`**: **44.15 ms** (`MAXDOP 4`) / **41.97 ms** (`MAXDOP 1`).
  - **4-Table Star Join (200K fact × 3 dims, selective)**: **37.74 ms**.
  - **200K Parallel `GROUP BY`**: **48.49 ms** (`MAXDOP 4`) vs **94.12 ms** (`MAXDOP 1`, **1.94× speedup**).
  - **OLTP Parity Retained**: Go Pinned Table Point Lookup (16W) **65,526 QPS**, `SELECT 1` **68,859 QPS**.
- **PostgreSQL 19.0 Optimizer Core (`v0.38`)**: Upgraded `pockettsql-planner` and `pockettsql-catalog` with PostgreSQL `REL_19_STABLE` optimizer techniques: 30K reservoir sampling + MCV list up to 100 entries with hypergeometric Wald CI pruning + physical ordering Pearson `correlation` (`__sys_column_stats.correlation`), Mackert-Lohman `index_pages_fetched` + `correlation^2` I/O cost and `HashMap`-accelerated `eqjoinsel`, `NOT NULL` constant folding (`IS [NOT] DISTINCT FROM`, `IS [NOT] NULL`, `COALESCE`), outer-join strength reduction (`LEFT/RIGHT -> INNER`, `FULL -> LEFT/RIGHT/INNER`, `LEFT -> AntiNullPad` on `not_null IS NULL`), `IN`/`EXISTS`/`NOT EXISTS` and non-null-proven `NOT IN` Semi/Anti-Join decorrelation, useless `LEFT JOIN` elimination & Self-Join Elimination (SJE), `InnerUnique` short-circuit on `HashJoin`/`MergeJoin`/`NestedLoopJoin`, mixed outer+inner DP reordering (`SpecialJoinInfo` + `join_is_legal_for_dp`, PG Identities 1 & 2), and `MinMaxIndexAgg` (`MIN`/`MAX` index shortcut) (`/healthz` `0.38.0`).
- **PostgreSQL 19.0 Scale & Execution (`v0.39`)**: Added Eager Partial/Final Combine Aggregation across unique star-schema dimension joins (`AggStage::{Full, EagerPartial, FinalCombine}` + `CombineAvg`), `Memoize` LRU rescan cache under `NestedLoopJoin` (including `ANTI`), `--work-mem-mb` (64 MiB default) Grace Hash multi-batch disk spill with RAII cleanup + MCV `skewBucket` pinning in RAM, `IncrementalSort` over presorted prefix `pathkeys` with early limit termination, and deterministic greedy + GEQO join search for `n > 10` tables (`/healthz` `0.39.0`). Measured local release throughput (Apple Silicon):
  - **200K Star-Join `GROUP BY`**: **51.86 ms** (`Eager Partial/Final Combine`) vs **61.83 ms** (`FORCE ORDER`); **4-Table Star Join (200K × 3 dims, selective)**: **33.46 ms**.
  - **50K × 50K Unindexed Semi/Anti-Joins**: `IN` **68.71 ms**, `EXISTS` **68.67 ms**, `NOT EXISTS` **76.53 ms**.
  - **200K `MIN(id), MAX(id)` Index Shortcut**: **6.45 ms**.
  - **OLTP Parity Retained**: Go Pinned Table Point Lookup (16W) **85,290 QPS**, `SELECT 1` **82,216 QPS**.
- **SQL Server Live TDS & `.bacpac` Migration Toolkit (`v0.40`)**: Added `crates/pockettsql-migrate` (`pockettsql-migrate` CLI + Rust library) and full-type persistent `TdsClient` in `pockettsql-tds` (`Encrypt=Disable|Optional|Require|Strict`, MS-TDS 7.4 `TransactionDescriptor` batch headers, and X.509 v1 SPKI fallback in `TrustAllServerCertVerifier` for SQL Server self-signed TLS certificates). Supports live single/multi-DB (`--all-user-dbs`, `--databases`) schema, constraint, `INCLUDE`/`WHERE` index (`CREATE INDEX ... INCLUDE (...)` now natively parsed/indexed), sequence, TVP, synonym, module (views/functions/SPs/triggers dependency-ordered), chunked row streaming, and `IDENTITY` reseed migration, plus offline DacFx `.bacpac` (`model.xml` via `roxmltree` + UTF-16LE/mixed-endian `.BCP` binary stream decoding across nullable & `NOT NULL` prefixes), `--dry-run`, `--verify` row/value equivalence checks, `--replace`, and `--json`, verified against live Microsoft SQL Server 2022 + DacFx 170 and always-on E2E suites (`/healthz` `0.40.0`).
- **Cross-Platform Windows, Linux & macOS Support (`v0.41`)**: Replaced hardcoded `/etc/ssl/...` CA lookups in `pockettsql-tds` (`tls.rs` and `fedauth.rs`) with cross-platform `rustls-native-certs` + `webpki-roots` fallback (`load_system_root_certs`) for native Windows Cert Store / macOS Keychain / Linux CA support; made TDE VFS path key normalization (`\\?\` / `\\?\UNC\` stripping + Windows backslash/case folding) and atomic file replacement (`replace_file_cross_platform` & `remove_file_retry`) Windows-safe; updated all Rust/C#/Node/Go test suites for `.exe` binary lookup and pure-Rust `PATH` search; packaged `pockettsql-migrate` alongside `pockettsql-server` in `Dockerfile`; expanded `.github/workflows/ci.yml` to a `ubuntu-latest`/`windows-latest`/`macos-latest` matrix; and added `.github/workflows/release.yml` for Linux (`x86_64`/`aarch64`), macOS (`aarch64`), and Windows (`x86_64`) release archives (`/healthz` `0.41.0`).

## Babelfish-Informed Compatibility & Assessment Wave (`v0.61` – `v0.65`)

- **Real `SET` Session Semantics & `@table` Rollback Survival (`v0.61`)**: Enforced `IMPLICIT_TRANSACTIONS`, `ROWCOUNT`, `DATEFIRST`, `DATEFORMAT`, `ANSI_NULLS`, `CONCAT_NULL_YIELDS_NULL`, `QUOTED_IDENTIFIER`, `ARITHABORT` / `ARITHIGNORE` / `ANSI_WARNINGS`, `PARSEONLY`, `CONTEXT_INFO`, and `ANSI_DEFAULTS`, plus `@@OPTIONS`, `@@DATEFIRST`, `@@LOCK_TIMEOUT`, `@@MICROSOFTVERSION`, `ROWCOUNT_BIG()`, and snapshot/restore isolation so `@table` variables survive `ROLLBACK TRAN` / `SAVE TRAN` rollbacks.
- **Babelfish Built-in Function Parity (`v0.62`)**: Added `ERROR_PROCEDURE()`, `TRIGGER_NESTLEVEL([obj_id])`, `HOST_ID()`, `IDENT_SEED()`, `IDENT_INCR()`, `STRING_ESCAPE(..., 'json')`, `BINARY_CHECKSUM(* | expr...)`, `sys.fn_varbintohexstr`, `sys.fn_varbintohexsubstring`, AES-256-GCM `ENCRYPTBYPASSPHRASE` / `DECRYPTBYPASSPHRASE`, and `COLLATIONPROPERTY`, `TYPEPROPERTY`, `LOGINPROPERTY`, and `ASSEMBLYPROPERTY`.
- **ODBC/JDBC Catalog SPs, `sp_reset_connection` & API Cursors (`v0.63`)**: Added `sp_datatype_info`, `sp_server_info`, `sp_statistics`, `sp_special_columns`, `sp_stored_procedures`, `sp_sproc_columns`, `sp_lock`, wired `sp_reset_connection` RPC, and completed API cursor RPCs (`sp_cursorprepare`, `sp_cursorexecute`, `sp_cursorunprepare`, `sp_cursor`, `sp_cursor_list`, `sp_describe_cursor` alongside `sp_cursoropen`/`sp_cursorfetch`/`sp_cursoroption`/`sp_cursorclose`).
- **Constraints, `OPENQUERY`, Partitioning, DB Roles & `pockettsql-migrate assess` (`v0.64`)**: Implemented `ALTER TABLE ... [WITH CHECK | WITH NOCHECK] CHECK | NOCHECK CONSTRAINT { ALL | name }` (`is_disabled`/`is_not_trusted`, `Msg 547`), `OPENQUERY(server, 'query')`, `CREATE/DROP PARTITION FUNCTION`, `CREATE/DROP PARTITION SCHEME`, `$PARTITION.pf(val)` + `sys.partition_*`, fixed DB role enforcement (`db_denydatareader`, `db_denydatawriter`, `db_ddladmin`) + `dbo` ownership chaining + dynamic SQL chain break, full DDL cache invalidation, `ALTER VIEW/PROCEDURE/FUNCTION/TRIGGER` parser dispatch, and `pockettsql-migrate assess` (`.sql`, `.bacpac`, live `--source`, `text`/`json`).
- **Babelfish T-SQL/TDS Compatibility Suite (`v0.65`)**: Verified 108 scenarios in `crates/pockettsql-server/tests/babelfish_compat_test.rs` covering `Engine` and live MS-TDS wire RPCs (`sp_reset_connection`, ODBC catalog SPs, ProcID API cursors), collations, `TRY/CATCH`, `MERGE`, `APPLY`, `PIVOT/UNPIVOT`, JSON/XML, time zones, window frames, `TVP`, and `MSTVF`.

## Architectural Scope Boundaries

The following capabilities remain out of scope by architectural design (SQLite/Rust standalone engine rather than Windows OS or JVM/.NET runtime hosting):

- **.NET CLR Bytecode Execution**: `CREATE ASSEMBLY` / `sp_configure 'clr enabled'` cannot host arbitrary MSIL/.NET assemblies inside the Rust process.
- **TB-Scale Clustered Columnstore OLAP**: Multi-terabyte columnar compressed segment storage and batch-mode SIMD warehouse analytics (Row-mode SQLite B-trees are used instead; DDL metadata views are emulated).
- **Windows Kernel Kerberos/SSPI Integrated Auth**: Native Windows domain controller SSPI ticket handshakes (Entra ID JWT/`FEDAUTHINFO`, SQL Logins, and TLS 1.3 client auth are supported).
- **Hekaton In-Memory OLTP Native C Compilation**: `WITH (MEMORY_OPTIMIZED = ON)` / `NATIVE_COMPILATION` generating & `dlopen`ing C DLLs (standard ACID/MVCC tables are used).

## Running Test Suites

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin pockettsql-server --bin pockettsql-migrate
cargo build --bin pockettsql-server --bin pockettsql-migrate

# .NET 10 (SqlClient, TDS 8.0, Always Encrypted, Dapper, EF Core 10 + IMigrator, Raft HA)
cd tests/dotnet-compat && /usr/local/share/dotnet/dotnet test DotnetCompat.csproj -p:UseMicrosoftTestingPlatformRunner=false --verbosity normal

# Node.js (mssql / tedious)
cd tests/node-compat && pnpm install && node --test

# Go (go-mssqldb)
cd tests/go-compat && go test -count=1 -v ./...

# Differential Oracle vs Microsoft SQL Server 2022
MSSQL_ORACLE_ADDR='127.0.0.1,11434' MSSQL_ORACLE_PASSWORD='OraclePass!2026' \
  cargo test -p pockettsql-server --test differential_oracle -- --nocapture
```
