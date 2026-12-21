# pockettsql-migrate

Assess T-SQL schemas and import SQL Server data into PocketTSQL.

```sh
cargo install --locked pockettsql-migrate
pockettsql-migrate --help
```

## Replacing a database

Stop all processes using the destination directory and back it up first.
With `--replace`, each database is staged separately. A failed load,
failed `--verify` check or fatal schema error leaves that target unchanged.
Earlier successful databases stay published if a later one fails.
Review the report for nonfatal warnings.

Allow space for the original database, a scratch database and a complete
copy of the imported database. Old files can remain after replacement.

[Documentation](https://pockettsql.com/docs/migration/) · [Compatibility](https://pockettsql.com/docs/compatibility/) · [Source](https://github.com/Pouchware/pockettsql)

Licensed under MIT or Apache-2.0, at your option.
