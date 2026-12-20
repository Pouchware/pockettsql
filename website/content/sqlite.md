Choose SQLite directly if your application already issues SQLite queries and uses a SQLite driver. PocketTSQL adds a T-SQL execution layer and an optional TDS listener for SQL Server clients.

## Compare query syntax

Given a table with a unique integer key, these queries request the same first row.

```sql
-- SQLite
SELECT id FROM scores ORDER BY id LIMIT 1;

-- PocketTSQL
SELECT TOP (1) id FROM scores ORDER BY id;
```

## Decide where to connect

For a Rust application that owns its database and uses T-SQL, try [the embedded engine](/docs/rust/). For a separate .NET process, use [SqlClient](/docs/clients/). Treat PocketTSQL's catalog and files as engine-managed storage. Use a schema and data import when changing engines.

[SQLite SQL syntax](https://www.sqlite.org/lang.html) · [PocketTSQL architecture](/docs/architecture/)
