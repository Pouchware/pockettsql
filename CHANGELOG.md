# Changelog

## 0.1.0 (unreleased)

First developer preview for local development and integration tests.

- Run a TDS server backed by SQLite in memory or on disk, or embed the Rust engine.
- Exercise stored procedures, triggers, JSON and XML queries from existing SQL Server clients.
- Assess a SQL script or BACPAC before importing it.
- Inspect readiness, engine version and metrics over HTTP.

### Known limits

SQLite locking, query plans and physical storage differ from SQL Server.
CLR execution and native Windows SSPI are unsupported. Validate production
workloads on the target SQL Server deployment. See the [compatibility matrix](README.md#compatibility).
