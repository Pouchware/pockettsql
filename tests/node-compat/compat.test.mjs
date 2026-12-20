import test, { before, after } from 'node:test';
import assert from 'node:assert/strict';
import net from 'node:net';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import sql from 'mssql';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '../..');
const exeName = process.platform === 'win32' ? 'pockettsql-server.exe' : 'pockettsql-server';
const binPath = path.join(process.env.CARGO_TARGET_DIR || path.join(repoRoot, 'target'), 'debug', exeName);

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      srv.close(() => resolve(addr.port));
    });
    srv.on('error', reject);
  });
}

let serverProc;
let port;
let pool;

async function connectWithRetry(cfg) {
  const deadline = Date.now() + 15000;
  let lastErr;
  while (Date.now() < deadline) {
    try {
      const p = await new sql.ConnectionPool(cfg).connect();
      return p;
    } catch (e) {
      lastErr = e;
      await new Promise((r) => setTimeout(r, 100));
    }
  }
  throw lastErr;
}

before(async () => {
  port = await getFreePort();
  serverProc = spawn(binPath, ['--host', '127.0.0.1', '--port', String(port), '--memory'], {
    cwd: repoRoot,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  pool = await connectWithRetry({
    server: '127.0.0.1',
    port,
    user: 'sa',
    password: 'TestPass123!',
    database: 'master',
    options: {
      encrypt: false,
      trustServerCertificate: true,
    },
  });
});

after(async () => {
  if (pool) await pool.close();
  if (serverProc && !serverProc.killed) {
    serverProc.kill('SIGTERM');
  }
});

test('basic query & parameterized SELECT', async () => {
  const res = await pool
    .request()
    .input('n', sql.Int, 42)
    .input('txt', sql.NVarChar(50), 'Merhaba')
    .query('SELECT @n AS Num, @txt AS Greeting, SERVERPROPERTY(\'ProductMajorVersion\') AS MajVer');
  assert.equal(res.recordset.length, 1);
  assert.equal(res.recordset[0].Num, 42);
  assert.equal(res.recordset[0].Greeting, 'Merhaba');
  assert.equal(String(res.recordset[0].MajVer), '16');
});

test('stored procedure with OUTPUT param', async () => {
  await pool.request().batch(`
    CREATE OR ALTER PROCEDURE dbo.usp_AddTen @In INT, @Out INT OUTPUT AS
    BEGIN
      SET @Out = @In + 10;
      SELECT @Out AS ResultVal;
    END
  `);
  const res = await pool
    .request()
    .input('In', sql.Int, 32)
    .output('Out', sql.Int)
    .execute('dbo.usp_AddTen');
  assert.equal(res.recordset[0].ResultVal, 42);
  assert.equal(res.output.Out, 42);
});

test('transactions commit and rollback', async () => {
  await pool.request().batch('CREATE TABLE dbo.NodeTx (Id INT PRIMARY KEY, Val NVARCHAR(30));');

  const tx1 = new sql.Transaction(pool);
  await tx1.begin();
  await new sql.Request(tx1).query("INSERT INTO dbo.NodeTx VALUES (1, N'committed')");
  await tx1.commit();

  const tx2 = new sql.Transaction(pool);
  await tx2.begin();
  await new sql.Request(tx2).query("INSERT INTO dbo.NodeTx VALUES (2, N'rolledback')");
  await tx2.rollback();

  const res = await pool.request().query('SELECT Id, Val FROM dbo.NodeTx ORDER BY Id');
  assert.equal(res.recordset.length, 1);
  assert.equal(res.recordset[0].Val, 'committed');
});

test('temp table, Turkish_CI_AS, AT TIME ZONE, JSON and XML', async () => {
  const res = await pool.request().batch(`
    CREATE TABLE #Items (Id INT, Name NVARCHAR(50) COLLATE Turkish_CI_AS);
    INSERT INTO #Items VALUES (1, N'istanbul'), (2, N'Ankara');
    DECLARE @x XML = N'<root><item id="7">hello</item></root>';
    SET @x.modify('replace value of (/root/item/text())[1] with "world"');
    SELECT
      (SELECT COUNT(*) FROM #Items WHERE Name = N'İSTANBUL') AS TrCount,
      JSON_VALUE(N'{"ok":true,"v":99}', '$.v') AS JsonV,
      @x.value('(/root/item)[1]', 'NVARCHAR(20)') AS XmlV,
      CAST(CAST('2026-06-15 12:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Turkey Standard Time' AS NVARCHAR(40)) AS TzIso;
  `);
  assert.equal(res.recordset[0].TrCount, 1);
  assert.equal(res.recordset[0].JsonV, '99');
  assert.equal(res.recordset[0].XmlV, 'world');
  assert.ok(res.recordset[0].TzIso.includes('+03:00'));
});

test('copied identity and rowversion columns keep independent generators', async () => {
  const res = await pool.request().batch(`
    CREATE TABLE dbo.NodeSource (Id INT IDENTITY(30,-4), V INT, Stamp ROWVERSION);
    INSERT dbo.NodeSource(V) VALUES (1),(2);
    SELECT V, Id AS CopiedId, Stamp INTO #NodeReplica FROM dbo.NodeSource;
    INSERT #NodeReplica(V) OUTPUT inserted.CopiedId VALUES (3);
    INSERT #NodeReplica(V) OUTPUT inserted.CopiedId VALUES (4);
    UPDATE #NodeReplica SET V=V OUTPUT deleted.Stamp, inserted.Stamp AS NewStamp WHERE V=1;
    SELECT Id, Stamp FROM dbo.NodeSource WHERE V=1;
    SELECT CopiedId, Stamp FROM #NodeReplica WHERE V=1;
  `);
  assert.equal(res.recordsets.length, 5);
  const [[third], [fourth], [change], [original], [copy]] = res.recordsets;
  assert.deepEqual([third.CopiedId, fourth.CopiedId], [22, 18]);
  assert.equal(copy.CopiedId, original.Id);
  assert.equal(original.Stamp.length, 8);
  assert.deepEqual(change.Stamp, original.Stamp);
  assert.notDeepEqual(change.NewStamp, original.Stamp);
  assert.deepEqual(copy.Stamp, change.NewStamp);
});

test('APPLY and JSON preserve exact input and null extension on RPC', async () => {
  const token = '12345678901234567890123456789.123456789';
  const document = `{"v":${token},"v":2,"other":1}`;
  const marker = '__POCKETTSQL_BLOB_HEX_V1__:4142';
  const payload = Buffer.from('00000102030405060708090a0b0c0dff', 'hex');
  const result = await pool.request()
    .input('doc', sql.NVarChar(sql.MAX), document)
    .input('marker', sql.NVarChar(64), marker)
    .input('payload', sql.VarBinary(16), payload)
    .query(`
      SELECT a.k, x.txt, x.bin, x.n
      FROM (VALUES(1),(2)) a(k)
      OUTER APPLY (
        SELECT @marker AS txt, @payload AS bin,
          JSON_VALUE(JSON_MODIFY(@doc, '$.other', 3), '$.v') AS n WHERE a.k=1
      ) x ORDER BY a.k;
      SELECT [value] AS n, [type] AS t FROM OPENJSON(@doc)
      WHERE [key]=N'v' ORDER BY LEN([value]);
    `);
  assert.equal(result.recordsets.length, 2);
  const [joined, members] = result.recordsets;
  assert.equal(joined.length, 2);
  assert.deepEqual(joined[0], {k: 1, txt: marker, bin: payload, n: token});
  assert.deepEqual(joined[1], {k: 2, txt: null, bin: null, n: null});
  assert.deepEqual(Array.from(members), [{n: '2', t: 2}, {n: token, t: 2}]);
});
