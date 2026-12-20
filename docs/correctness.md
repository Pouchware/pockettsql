# Correctness work log

This is a working audit, not a compatibility certificate. Keep open items until
there is evidence for each execution path. Track live runs separately from
local regression results. See [test commands](testing.md).

## Audit and backlog

| Area | Current evidence and classification | Next verification |
| --- | --- | --- |
| Parameter binding | Known divergence. Cached RPC bindings parse again and substitute zero or NULL on invalid input. | Compare cold and warm SELECT and DML with the same typed parameters, including failures. |
| Result materialization | Known divergence. Raw streaming checks INT alone. Buffered decoding enforces more widths but can also default to zero. | Share checked numeric decoding. Compare wire and embedded values and errors. |
| Lexer, parser, AST | Implemented, unverified across profiles. | Generate nested queries with comments, quoted identifiers and scope shadowing. Check rejected syntax and locations. |
| Name resolution, types, catalog | Partial. Branch widening and projection type inference have separate rules. | Compare derived tables, CTEs, views, routines and result metadata. |
| Evaluation and lowering | Partial. Conversion rules live in the binder, engine and catalog. | Trace casts, assignments and mixed numeric expressions including session settings. |
| Plans and rewrites | Implemented, unverified across paths. | Compare repeated executions, plan invalidation, join algorithms, parallelism and NULLs. |
| Enterprise queries | Unverified. | Start with clipped, overlapping downtime and shift OEE. Add inventory, ledger, BOM, time series and ORM workloads. |
| Storage, transactions and recovery | Partial. Explicit rollback has bounded identity coverage. | Check competing writes, statement failure, cancellation, disconnect, crash and restart using persistent storage. |
| TDS, clients and errors | Partial. The existing sqlcmd differential harness flattens trimmed display values. | Compare typed rowsets, errors, order, multiplicity, metadata, row counts and final state through the same driver. |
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
