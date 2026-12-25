import test, { before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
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

async function connectWithRetry(cfg) {
  const deadline = Date.now() + 15000;
  let lastErr;
  while (Date.now() < deadline) {
    try {
      return await new sql.ConnectionPool(cfg).connect();
    } catch (e) {
      lastErr = e;
      await new Promise((r) => setTimeout(r, 100));
    }
  }
  throw lastErr;
}

function getOracleConfig(database = 'master') {
  const addr = process.env.MSSQL_ORACLE_TYPED_ADDR;
  if (!addr) {
    if (process.env.MSSQL_ORACLE_REQUIRED === '1') {
      throw new Error('MSSQL_ORACLE_REQUIRED=1 but MSSQL_ORACLE_TYPED_ADDR is unset');
    }
    return null;
  }
  const [server, portStr] = addr.split(',');
  const password = process.env.MSSQL_ORACLE_PASSWORD;
  if (!password) {
    throw new Error('Missing MSSQL_ORACLE_PASSWORD');
  }
  return {
    server,
    port: Number(portStr || 1433),
    user: 'sa',
    password,
    database,
    options: {
      encrypt: true,
      trustServerCertificate: true,
    },
  };
}

let serverProc;
let pocketPort;

function getPocketConfig(database = 'master') {
  return {
    server: '127.0.0.1',
    port: pocketPort,
    user: 'sa',
    password: 'TestPass123!',
    database,
    options: {
      encrypt: false,
      trustServerCertificate: true,
    },
  };
}

async function runIsolated(prefix, masterCfg, dbCfgFactory, isRef, fn) {
  const db = `${prefix}_${crypto.randomBytes(6).toString('hex')}`;
  const master = await new sql.ConnectionPool(masterCfg).connect();
  await master.request().batch(`CREATE DATABASE [${db}]`);
  let dbPool;
  try {
    dbPool = await new sql.ConnectionPool(dbCfgFactory(db)).connect();
    return await fn(dbPool, isRef);
  } finally {
    if (dbPool) await dbPool.close();
    for (let attempt = 0; ; attempt++) {
      try {
        const dropSql = isRef
          ? `IF DB_ID(N'${db}') IS NOT NULL BEGIN ALTER DATABASE [${db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [${db}]; END`
          : `IF DB_ID(N'${db}') IS NOT NULL DROP DATABASE [${db}]`;
        await master.request().batch(dropSql);
        break;
      } catch (e) {
        if (attempt >= 5) throw e;
        await new Promise((r) => setTimeout(r, 50 << attempt));
      }
    }
    await master.close();
  }
}

async function runDual(prefix, fn) {
  const pocketRes = await runIsolated(prefix, getPocketConfig('master'), getPocketConfig, false, fn);
  const oracleMaster = getOracleConfig('master');
  if (oracleMaster) {
    const refRes = await runIsolated(prefix, oracleMaster, getOracleConfig, true, fn);
    assert.deepEqual(pocketRes, refRes);
  }
  return pocketRes;
}

before(async () => {
  pocketPort = await getFreePort();
  const dataDir = process.env.POCKETTSQL_TEST_DATA_DIR;
  const args = ['--host', '127.0.0.1', '--port', String(pocketPort)];
  if (dataDir) {
    args.push('--data-dir', dataDir, '--synchronous', 'full');
  } else {
    args.push('--memory');
  }
  serverProc = spawn(binPath, args, {
    cwd: repoRoot,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  const probe = await connectWithRetry(getPocketConfig('master'));
  await probe.close();
});

after(async () => {
  if (serverProc && !serverProc.killed) {
    serverProc.kill('SIGTERM');
  }
});

test('Prisma patterns: _prisma_migrations, OUTPUT INTO @inserted, ORDER BY (SELECT NULL) OFFSET/FETCH, FOR JSON PATH', async () => {
  const res = await runDual('NodePrisma', async (pool) => {
    await pool.request().batch(`
      CREATE TABLE [dbo].[_prisma_migrations] (
        [id] VARCHAR(36) NOT NULL,
        [checksum] VARCHAR(64) NOT NULL,
        [finished_at] DATETIMEOFFSET,
        [migration_name] NVARCHAR(250) NOT NULL,
        [logs] NVARCHAR(MAX),
        [rolled_back_at] DATETIMEOFFSET,
        [started_at] DATETIMEOFFSET NOT NULL CONSTRAINT [_prisma_migrations_started_at_df] DEFAULT CURRENT_TIMESTAMP,
        [applied_steps_count] INT NOT NULL CONSTRAINT [_prisma_migrations_applied_steps_count_df] DEFAULT 0,
        CONSTRAINT [_prisma_migrations_pkey] PRIMARY KEY CLUSTERED ([id])
      );
      CREATE TABLE [dbo].[User] (
        [id] INT IDENTITY(1,1) NOT NULL,
        [email] NVARCHAR(120) NOT NULL,
        [name] NVARCHAR(100),
        CONSTRAINT [User_pkey] PRIMARY KEY CLUSTERED ([id]),
        CONSTRAINT [User_email_key] UNIQUE NONCLUSTERED ([email])
      );
      CREATE TABLE [dbo].[Post] (
        [id] INT IDENTITY(1,1) NOT NULL,
        [title] NVARCHAR(120) NOT NULL,
        [published] BIT NOT NULL CONSTRAINT [Post_published_df] DEFAULT 0,
        [authorId] INT NOT NULL,
        CONSTRAINT [Post_pkey] PRIMARY KEY CLUSTERED ([id]),
        CONSTRAINT [Post_authorId_fkey] FOREIGN KEY ([authorId]) REFERENCES [dbo].[User]([id]) ON DELETE CASCADE ON UPDATE CASCADE
      );
    `);

    // Prisma create with OUTPUT INSERTED INTO @inserted
    const created = await pool.request()
      .input('P1', sql.NVarChar(120), 'ada@example.com')
      .input('P2', sql.NVarChar(100), 'Ada')
      .input('P3', sql.NVarChar(120), 'grace@example.com')
      .input('P4', sql.NVarChar(100), null)
      .query(`
        DECLARE @inserted TABLE ([id] INT, [email] NVARCHAR(120), [name] NVARCHAR(100));
        INSERT INTO [dbo].[User] ([email], [name])
        OUTPUT INSERTED.[id], INSERTED.[email], INSERTED.[name] INTO @inserted
        VALUES (@P1, @P2), (@P3, @P4);
        SELECT [id], [email], [name] FROM @inserted ORDER BY [id];
      `);

    await pool.request().batch(`
      INSERT INTO [dbo].[Post] ([title], [published], [authorId]) VALUES
        (N'First', 1, 1), (N'Second', 0, 1), (N'Third', 1, 2);
    `);

    // Prisma pagination with ORDER BY (SELECT NULL) OFFSET/FETCH
    const page = await pool.request()
      .input('P1', sql.Int, 1)
      .input('P2', sql.Int, 2)
      .query(`
        SELECT [title] FROM [dbo].[Post]
        ORDER BY [id] ASC
        OFFSET @P1 ROWS FETCH NEXT @P2 ROWS ONLY;
      `);

    const unorderedSkip = await pool.request()
      .input('P1', sql.Int, 0)
      .input('P2', sql.Int, 3)
      .query(`
        SELECT COUNT(*) AS cnt FROM (
          SELECT [id] FROM [dbo].[Post]
          ORDER BY (SELECT NULL)
          OFFSET @P1 ROWS FETCH NEXT @P2 ROWS ONLY
        ) t;
      `);

    // Prisma nested relation serialization via FOR JSON PATH
    const jsonUsers = await pool.request().query(`
      SELECT
        u.[email],
        u.[name],
        (
          SELECT p.[title], p.[published]
          FROM [dbo].[Post] p
          WHERE p.[authorId] = u.[id]
          ORDER BY p.[id]
          FOR JSON PATH
        ) AS postsJson
      FROM [dbo].[User] u
      ORDER BY u.[id]
      FOR JSON PATH, INCLUDE_NULL_VALUES;
    `);
    const rawJson = Object.values(jsonUsers.recordset[0])[0];
    const parsedUsers = JSON.parse(rawJson);

    // Prisma FOR JSON PATH, WITHOUT_ARRAY_WRAPPER
    const singleObjRes = await pool.request().query(`
      SELECT [id], [email] FROM [dbo].[User] WHERE [id] = 1
      FOR JSON PATH, WITHOUT_ARRAY_WRAPPER;
    `);
    const singleObj = JSON.parse(Object.values(singleObjRes.recordset[0])[0]);

    return {
      created: created.recordset,
      page: page.recordset.map((r) => r.title),
      unorderedCount: unorderedSkip.recordset[0].cnt,
      parsedUsers,
      singleObj,
    };
  });

  assert.equal(res.created.length, 2);
  assert.deepEqual(res.page, ['Second', 'Third']);
  assert.equal(res.unorderedCount, 3);
  assert.equal(res.singleObj.email, 'ada@example.com');
  assert.equal(res.parsedUsers[1].name, null);
});

test('Drizzle patterns: OUTPUT INSERTED/DELETED, CTE + COUNT(*) OVER() pagination, MERGE upsert, OPENJSON', async () => {
  const res = await runDual('NodeDrizzle', async (pool) => {
    await pool.request().batch(`
      CREATE TABLE [dbo].[articles] (
        [id] INT IDENTITY(1,1) PRIMARY KEY,
        [slug] NVARCHAR(60) NOT NULL UNIQUE,
        [title] NVARCHAR(120) NOT NULL,
        [views] INT NOT NULL DEFAULT 0,
        [meta] NVARCHAR(MAX) NOT NULL DEFAULT N'{}'
      );
    `);

    // Drizzle INSERT ... OUTPUT INSERTED.*
    const ins = await pool.request()
      .input('p0', sql.NVarChar(60), 'hello-tsql')
      .input('p1', sql.NVarChar(120), 'Hello T-SQL')
      .input('p2', sql.NVarChar(sql.MAX), '{"lang":"en","score":10}')
      .input('p3', sql.NVarChar(60), 'rust-sqlite')
      .input('p4', sql.NVarChar(120), 'Rust SQLite')
      .input('p5', sql.NVarChar(sql.MAX), '{"lang":"tr","score":25}')
      .query(`
        INSERT INTO [dbo].[articles] ([slug], [title], [meta])
        OUTPUT INSERTED.[id], INSERTED.[slug], INSERTED.[views]
        VALUES (@p0, @p1, @p2), (@p3, @p4, @p5);
      `);

    // Drizzle MERGE upsert with OUTPUT $action, INSERTED.*
    const merged = await pool.request()
      .input('p0', sql.NVarChar(60), 'hello-tsql')
      .input('p1', sql.NVarChar(120), 'Hello T-SQL v2')
      .input('p2', sql.NVarChar(60), 'new-post')
      .input('p3', sql.NVarChar(120), 'New Post')
      .query(`
        MERGE INTO [dbo].[articles] AS [t]
        USING (VALUES (@p0, @p1), (@p2, @p3)) AS [s]([slug], [title])
        ON [t].[slug] = [s].[slug]
        WHEN MATCHED THEN UPDATE SET [t].[title] = [s].[title], [t].[views] = [t].[views] + 1
        WHEN NOT MATCHED THEN INSERT ([slug], [title]) VALUES ([s].[slug], [s].[title])
        OUTPUT $action AS [act], INSERTED.[slug], INSERTED.[title], INSERTED.[views];
      `);

    // Drizzle CTE + window COUNT(*) OVER() + JSON_VALUE + OFFSET/FETCH
    const paged = await pool.request()
      .input('off', sql.Int, 0)
      .input('lim', sql.Int, 2)
      .query(`
        WITH [filtered] AS (
          SELECT [id], [slug], [title], CAST(ISNULL(JSON_VALUE([meta], '$.score'), '0') AS INT) AS [score]
          FROM [dbo].[articles]
        )
        SELECT [slug], [title], [score], COUNT(*) OVER() AS [totalCount]
        FROM [filtered]
        ORDER BY [score] DESC, [slug] ASC
        OFFSET @off ROWS FETCH NEXT @lim ROWS ONLY;
      `);

    // Drizzle DELETE ... OUTPUT DELETED.*
    const deleted = await pool.request()
      .input('slug', sql.NVarChar(60), 'new-post')
      .query(`
        DELETE FROM [dbo].[articles]
        OUTPUT DELETED.[slug], DELETED.[title]
        WHERE [slug] = @slug;
      `);

    return {
      inserted: ins.recordset,
      merged: merged.recordset.sort((a, b) => a.slug.localeCompare(b.slug)),
      paged: paged.recordset,
      deleted: deleted.recordset,
    };
  });

  assert.equal(res.inserted.length, 2);
  assert.equal(res.merged.length, 2);
  assert.equal(res.paged[0].totalCount, 3);
  assert.equal(res.paged[0].slug, 'rust-sqlite');
  assert.equal(res.deleted[0].slug, 'new-post');
});

test('Knex & TypeORM patterns: numeric @0/@1 params, migration lock, savepoints, STRING_AGG, schema introspection', async () => {
  const res = await runDual('NodeKnexTypeOrm', async (pool) => {
    await pool.request().batch(`
      CREATE TABLE [dbo].[knex_migrations_lock] (
        [index] INT IDENTITY(1,1) PRIMARY KEY,
        [is_locked] INT NOT NULL DEFAULT 0
      );
      INSERT INTO [dbo].[knex_migrations_lock] ([is_locked]) VALUES (0);

      CREATE TABLE [dbo].[customers] (
        [id] INT IDENTITY(1,1) CONSTRAINT [PK_customers] PRIMARY KEY,
        [code] VARCHAR(20) NOT NULL CONSTRAINT [UQ_customers_code] UNIQUE,
        [tier] NVARCHAR(20) NOT NULL CONSTRAINT [DF_customers_tier] DEFAULT (N'standard'),
        CONSTRAINT [CK_customers_code] CHECK (LEN([code]) >= 2)
      );
      CREATE TABLE [dbo].[orders] (
        [id] INT IDENTITY(1,1) CONSTRAINT [PK_orders] PRIMARY KEY,
        [customer_id] INT NOT NULL CONSTRAINT [FK_orders_customer] FOREIGN KEY REFERENCES [dbo].[customers]([id]),
        [label] NVARCHAR(40) NOT NULL
      );
      CREATE INDEX [IX_orders_customer_id] ON [dbo].[orders]([customer_id]);
    `);

    // Knex atomic lock acquisition
    const lock1 = await pool.request().query(`
      UPDATE [dbo].[knex_migrations_lock] SET [is_locked] = 1 WHERE [is_locked] = 0;
      SELECT @@ROWCOUNT AS acquired;
    `);
    const lock2 = await pool.request().query(`
      UPDATE [dbo].[knex_migrations_lock] SET [is_locked] = 1 WHERE [is_locked] = 0;
      SELECT @@ROWCOUNT AS acquired;
    `);

    // TypeORM numeric parameter names (@0, @1, @2) via sp_executesql
    const typeOrmParams = await pool.request()
      .input('0', sql.VarChar(20), 'C01')
      .input('1', sql.NVarChar(20), 'gold')
      .input('2', sql.VarChar(20), 'C02')
      .query(`
        INSERT INTO [dbo].[customers] ([code], [tier])
        OUTPUT INSERTED.[id], INSERTED.[code], INSERTED.[tier]
        VALUES (@0, @1), (@2, DEFAULT);
      `);

    await pool.request().batch(`
      INSERT INTO [dbo].[orders] ([customer_id], [label]) VALUES (1, N'Alpha'), (1, N'Beta'), (2, N'Gamma');
    `);

    // Knex savepoints inside a single session
    const spRes = await pool.request().batch(`
      BEGIN TRANSACTION;
      INSERT INTO [dbo].[orders] ([customer_id], [label]) VALUES (2, N'Keep');
      SAVE TRANSACTION sp_one;
      INSERT INTO [dbo].[orders] ([customer_id], [label]) VALUES (2, N'Discard');
      ROLLBACK TRANSACTION sp_one;
      COMMIT TRANSACTION;
      SELECT c.[code], STRING_AGG(o.[label], N',') WITHIN GROUP (ORDER BY o.[label]) AS labels
      FROM [dbo].[customers] c
      INNER JOIN [dbo].[orders] o ON o.[customer_id] = c.[id]
      GROUP BY c.[code]
      ORDER BY c.[code];
    `);

    // ORM Schema Introspection (INFORMATION_SCHEMA + sys.*)
    const infoTables = await pool.request().query(`
      SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE
      FROM INFORMATION_SCHEMA.TABLES
      WHERE TABLE_SCHEMA = 'dbo' AND TABLE_NAME IN ('customers', 'orders')
      ORDER BY TABLE_NAME;
    `);

    const infoCols = await pool.request().query(`
      SELECT TABLE_NAME, COLUMN_NAME, DATA_TYPE, IS_NULLABLE, CHARACTER_MAXIMUM_LENGTH
      FROM INFORMATION_SCHEMA.COLUMNS
      WHERE TABLE_SCHEMA = 'dbo' AND TABLE_NAME IN ('customers', 'orders')
      ORDER BY TABLE_NAME, ORDINAL_POSITION;
    `);

    const sysFks = await pool.request().query(`
      SELECT
        fk.name AS fkName,
        OBJECT_NAME(fk.parent_object_id) AS childTable,
        pc.name AS childCol,
        OBJECT_NAME(fk.referenced_object_id) AS parentTable,
        rc.name AS parentCol
      FROM sys.foreign_keys fk
      INNER JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id
      INNER JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id
      INNER JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id
      ORDER BY fk.name;
    `);

    const sysChecks = await pool.request().query(`
      SELECT cc.name AS checkName, OBJECT_NAME(cc.parent_object_id) AS tableName
      FROM sys.check_constraints cc
      WHERE OBJECT_NAME(cc.parent_object_id) = 'customers'
      ORDER BY cc.name;
    `);

    const sysDefaults = await pool.request().query(`
      SELECT dc.name AS defaultName, OBJECT_NAME(dc.parent_object_id) AS tableName, c.name AS colName
      FROM sys.default_constraints dc
      INNER JOIN sys.columns c ON c.object_id = dc.parent_object_id AND c.column_id = dc.parent_column_id
      WHERE OBJECT_NAME(dc.parent_object_id) = 'customers'
      ORDER BY dc.name;
    `);

    return {
      lock1: lock1.recordset[0].acquired,
      lock2: lock2.recordset[0].acquired,
      typeOrmParams: typeOrmParams.recordset,
      labelsByCustomer: spRes.recordset,
      infoTables: infoTables.recordset,
      infoCols: infoCols.recordset,
      sysFks: sysFks.recordset,
      sysChecks: sysChecks.recordset,
      sysDefaults: sysDefaults.recordset,
    };
  });

  assert.equal(res.lock1, 1);
  assert.equal(res.lock2, 0);
  assert.equal(res.typeOrmParams.length, 2);
  assert.equal(res.typeOrmParams[1].tier, 'standard');
  assert.deepEqual(res.labelsByCustomer, [
    { code: 'C01', labels: 'Alpha,Beta' },
    { code: 'C02', labels: 'Gamma,Keep' },
  ]);
  assert.equal(res.sysFks.length, 1);
  assert.equal(res.sysChecks.length, 1);
  assert.equal(res.sysDefaults.length, 1);
});
