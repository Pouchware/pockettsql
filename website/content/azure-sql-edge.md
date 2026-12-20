If your team used Azure SQL Edge for local development, first identify what the container provided. A test that needs a SQL login and a few stored procedures has different requirements from a deployed edge workload.

## Inventory dependencies

- Save your schema and a small synthetic dataset while you can still access the original environment.
- List device integrations, streaming features, scheduled tasks and external services separately from ordinary queries.
- Run a [schema assessment](/docs/migration/) and review unsupported statements before importing data.

## Validate the replacement

Try the portable query subset on a [local TDS listener](/docs/server/). Retest transactions and driver metadata against the Microsoft engine you plan to deploy. PocketTSQL does not provide an Azure edge deployment platform or a migration path for device management.

Consult [Microsoft’s Azure SQL Edge documentation](https://learn.microsoft.com/en-us/azure/azure-sql-edge/overview) for product lifecycle and migration guidance.
