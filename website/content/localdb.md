[LocalDB](https://learn.microsoft.com/en-us/sql/database-engine/configure-windows/sql-server-express-localdb) is a developer feature of SQL Server Express on Windows. Keep it when you need Microsoft engine behavior or an existing LocalDB database file. For a portable test that connects over TCP, evaluate PocketTSQL on the platforms your team uses.

## Change the connection

Start the [temporary instance](/docs/quick-start/). In your test configuration replace the LocalDB instance name and integrated authentication with the loopback endpoint and SQL login.

```text
Server=127.0.0.1,14333;Database=master;User Id=sa;Password=LocalDemo42!;Encrypt=False;
```

## Recreate the schema

Remove any `AttachDbFilename` setting. PocketTSQL cannot attach an MDF file. Apply your migration scripts to the empty instance, seed a small dataset and compare queries. Use the [migration assessment](/docs/migration/) to identify unsupported statements first.
