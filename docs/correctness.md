# Correctness work log

This is a working audit, not a compatibility certificate. Keep open items until
there is evidence for each execution path. Track live runs separately from
local regression results. See [test commands](testing.md).

## Audit and backlog

| Area | Current evidence and classification | Next verification |
| --- | --- | --- |
| Parameter binding | Partial. Cold and cached invalid numeric RPC cases covered locally. | Compare cold and warm SELECT and DML with the same typed parameters, including failures. |
| Result materialization | Partial. Shared checked numeric decoding for buffered and streaming paths. | Share checked numeric decoding. Compare wire and embedded values and errors. |
| Lexer, parser, AST | Implemented, unverified across profiles. | Generate nested queries with comments, quoted identifiers and scope shadowing. Check rejected syntax and locations. |
| Name resolution, types, catalog | Partial. Branch widening and projection type inference have separate rules. | Compare derived tables, CTEs, views, routines and result metadata. |
| Evaluation and lowering | Partial. Conversion rules live in the binder, engine and catalog. | Trace casts, assignments and mixed numeric expressions including session settings. |
| Plans and rewrites | Implemented, unverified across paths. | Compare repeated executions, plan invalidation, join algorithms, parallelism and NULLs. |
| Enterprise queries | Partial. Shift OEE with clipped overlapping intervals passed 288 local comparisons across three seeds. | Check the same fixture with live SqlClient. Add inventory, ledger, BOM, time series and ORM workloads. |
| Storage, transactions and recovery | Partial. Explicit rollback has bounded identity coverage. | Check competing writes, statement failure, cancellation, disconnect, crash and restart using persistent storage. |
| TDS, clients and errors | Partial. The existing sqlcmd differential harness flattens trimmed display values. | Run the typed SqlClient workload matrix. Check VARCHAR wire metadata and non-ASCII code pages. |
| Feature inventory | Incomplete. | Map advertised claims to tests by version. Identify no-op, stub and unsupported paths. |
| Live oracle | Pending. No configured Microsoft SQL Server 2022 or 2025 endpoint. | Run both, then other advertised versions. Azure SQL Edge is not a substitute. |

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
7. Never infer INSERT success from a tuple count. Deferred UPDATE still
   needs assignment validation and replay failures need atomic cleanup.

## Local measurements

- The bounded three-parameter RPC test warmed the plan and executed 1,000
  calls. Rust heap allocations fell from 8,000 to zero. SQLite allocations
  are outside that counter. Debug throughput varied from 337k to 620k QPS
  on one thread and 825k to 3.04M on eight. Repeat interleaved release
  benchmarks before drawing throughput conclusions.
- After numeric assignment checks, local fixtures passed 700 cases at
  compatibility 160 (6 skipped) and 705 at 170 (1 skipped). These runs
  preceded the Unicode and transaction changes. Live verification is pending.
