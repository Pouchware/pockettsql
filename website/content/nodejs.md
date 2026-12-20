Keep the [Quick Start server](/docs/quick-start/) running. In a new directory, run `npm init -y` and `npm install mssql@11`. Save the following as `check.mjs`.

## Check a typed parameter

```javascript
import assert from "node:assert/strict";
import sql from "mssql";

const pool = await new sql.ConnectionPool({
  server: "127.0.0.1", port: 14333, database: "master",
  user: "sa", password: "LocalDemo42!",
  options: { encrypt: false }
}).connect();

try {
  const result = await pool.request()
    .input("answer", sql.Int, 42)
    .query("SELECT @answer AS answer");
  assert.equal(result.recordset[0].answer, 42);
} finally {
  await pool.close();
}
```

Run `node check.mjs`. A successful process exits silently. Use these unencrypted settings only on loopback.

## Isolate parallel workers

Give each test worker a separate port and pool. Close the pool before stopping its server so a later test cannot reuse a connection to an earlier instance. For a runnable suite, see the [Node.js driver tests](https://github.com/PocketTSQL/pockettsql/tree/main/tests/node-compat).
