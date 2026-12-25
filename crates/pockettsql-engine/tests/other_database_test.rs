//! Names with a database belong to that database, and never to a similar
//! object of the current one.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn rows(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let sets = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    sets.flatten().map(|row| row.iter().map(SqlValue::to_display_string).collect::<Vec<_>>().join("|")).collect()
}

/// Both databases have the same names with other contents.
fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch("CREATE DATABASE there").unwrap();
    for database in ["master", "there"] {
        s.execute_batch(&format!("USE {database}; CREATE TABLE dbo.t(id int, v varchar(20)); INSERT dbo.t VALUES (1, '{database}')")).unwrap();
        for sql in [
            "CREATE VIEW dbo.v AS SELECT id, v FROM t",
            "CREATE VIEW dbo.nested AS SELECT id, v, DB_NAME() AS d FROM dbo.v WHERE id IN (SELECT id FROM t)",
            "CREATE FUNCTION dbo.f(@a int) RETURNS varchar(20) AS BEGIN RETURN (SELECT MAX(v) FROM dbo.t) END",
            "CREATE FUNCTION dbo.i(@a int) RETURNS TABLE AS RETURN SELECT id, v FROM dbo.t WHERE id = @a",
            "CREATE SYNONYM dbo.s FOR dbo.t",
        ] {
            s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
    s.execute_batch("USE master").unwrap();
    s
}

#[test]
fn reads_stay_in_the_named_database() {
    let mut s = session();
    for (sql, expected) in [
        ("SELECT v FROM there.dbo.v", "there"),
        ("SELECT v, d FROM there.dbo.nested", "there|there"),
        ("SELECT v, d FROM dbo.nested", "master|master"),
        ("SELECT there.dbo.f(1), dbo.f(1)", "there|master"),
        ("SELECT v FROM there.dbo.i(1)", "there"),
        ("SELECT v FROM there.dbo.s", "there"),
        ("SELECT a.v, b.v FROM dbo.v a JOIN there.dbo.v b ON b.id = a.id", "master|there"),
        ("WITH t AS (SELECT 1 AS id, 'cte' AS v) SELECT x.v, t.v FROM dbo.v x JOIN t ON t.id = x.id", "master|cte"),
    ] {
        assert_eq!(rows(&mut s, sql), [expected], "{sql}");
    }
    s.execute_batch("DROP VIEW dbo.nested; EXEC there..sp_executesql N'DROP VIEW dbo.v'").unwrap();
    assert_eq!(s.execute_batch("SELECT * FROM there.dbo.v").unwrap_err().number, 208);
}

#[test]
fn writes_go_to_the_named_database() {
    let mut s = session();
    s.execute_batch("INSERT there.dbo.v VALUES (2, 'new')").unwrap();
    s.execute_batch("UPDATE there.dbo.v SET v = 'changed' WHERE id = 2").unwrap();
    s.execute_batch("UPDATE x SET v = m.v FROM there.dbo.t x JOIN dbo.t m ON m.id = x.id").unwrap();
    s.execute_batch("MERGE there.dbo.t AS x USING dbo.t AS m ON m.id = x.id + 1 WHEN NOT MATCHED THEN INSERT VALUES (3, m.v);").unwrap();
    s.execute_batch("SELECT * INTO there.dbo.made FROM dbo.t").unwrap();
    s.execute_batch("INSERT dbo.t OUTPUT inserted.* INTO there.dbo.made VALUES (4, 'both')").unwrap();
    assert_eq!(rows(&mut s, "SELECT id, v FROM there.dbo.t ORDER BY id"), ["1|master", "2|changed", "3|master"]);
    assert_eq!(rows(&mut s, "SELECT id, v FROM there.dbo.made ORDER BY id"), ["1|master", "4|both"]);
    assert_eq!(rows(&mut s, "SELECT id, v FROM dbo.t ORDER BY id"), ["1|master", "4|both"]);
    s.execute_batch("CREATE INDEX i ON there.dbo.made(id); ALTER TABLE there.dbo.made ADD x int; TRUNCATE TABLE there.dbo.made; DROP TABLE there.dbo.made").unwrap();
    assert_eq!(rows(&mut s, "SELECT DB_NAME()"), ["master"]);
}

#[test]
fn triggers_of_the_other_database_run_there_in_and_out_of_transactions() {
    let mut s = session();
    s.execute_batch("USE there; CREATE TABLE dbo.seen(what varchar(40))").unwrap();
    s.execute_batch("CREATE TRIGGER dbo.tr ON dbo.t AFTER INSERT AS INSERT dbo.seen SELECT CONCAT(DB_NAME(), id) FROM inserted").unwrap();
    s.execute_batch("USE master; CREATE TABLE #mine(id int); INSERT #mine VALUES (7)").unwrap();
    s.execute_batch("INSERT there.dbo.t SELECT id, 'x' FROM #mine").unwrap();
    assert_eq!(rows(&mut s, "SELECT what FROM there.dbo.seen"), ["there7"]);
    assert_eq!(rows(&mut s, "SELECT id FROM #mine"), ["7"]);
    // Cross-DB INSERT with trigger inside an open transaction rolls back atomically.
    s.execute_batch("BEGIN TRAN; INSERT there.dbo.t VALUES (8, 'y'); ROLLBACK").unwrap();
    assert_eq!(rows(&mut s, "SELECT what FROM there.dbo.seen ORDER BY what"), ["there7"]);
    assert_eq!(rows(&mut s, "SELECT id, v FROM there.dbo.t ORDER BY id"), ["1|there", "7|x"]);
    // Cross-DB INSERT with trigger and UPDATE inside an open transaction commit atomically.
    s.execute_batch("BEGIN TRAN; INSERT there.dbo.t VALUES (8, 'y'); UPDATE there.dbo.t SET v = 'z' WHERE id = 7; COMMIT").unwrap();
    assert_eq!(rows(&mut s, "SELECT what FROM there.dbo.seen ORDER BY what"), ["there7", "there8"]);
    assert_eq!(rows(&mut s, "SELECT id, v FROM there.dbo.t ORDER BY id"), ["1|there", "7|z", "8|y"]);
}

fn verify_cross_db_transactions(engine: &Engine) {
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE DATABASE xdb1; CREATE DATABASE xdb2;").unwrap();
    s.execute_batch("USE xdb1; CREATE TABLE dbo.t1(id INT PRIMARY KEY, v VARCHAR(30));").unwrap();
    s.execute_batch(
        "USE xdb2;
         CREATE TABLE dbo.t2(id INT PRIMARY KEY, v VARCHAR(30));
         CREATE TABLE dbo.tid(id INT IDENTITY(1,1) PRIMARY KEY, v VARCHAR(20));",
    ).unwrap();

    // 1. Atomic cross-DB ROLLBACK and COMMIT across xdb1, xdb2, and tempdb
    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         INSERT INTO dbo.t1 VALUES (1, 'a');
         INSERT INTO xdb2.dbo.t2 VALUES (1, 'b');
         SELECT 1 AS k INTO tempdb..xdb_kperm;
         ROLLBACK;",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb1.dbo.t1"), ["0"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb2.dbo.t2"), ["0"]);
    assert_eq!(rows(&mut s, "SELECT OBJECT_ID('tempdb..xdb_kperm')"), ["NULL"]);

    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         INSERT INTO dbo.t1 VALUES (1, 'a');
         INSERT INTO xdb2.dbo.t2 VALUES (2, 'b');
         CREATE TABLE tempdb..xdb_kperm(k INT);
         INSERT INTO tempdb..xdb_kperm VALUES (7);
         COMMIT;",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT id, v FROM xdb1.dbo.t1"), ["1|a"]);
    assert_eq!(rows(&mut s, "SELECT id, v FROM xdb2.dbo.t2"), ["2|b"]);
    assert_eq!(rows(&mut s, "SELECT k FROM tempdb..xdb_kperm"), ["7"]);
    s.execute_batch("DROP TABLE tempdb..xdb_kperm").unwrap();

    // 2. Cross-DB savepoints: savepoint created before second DB is enlisted, plus nested savepoints
    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         INSERT INTO dbo.t1 VALUES (10, 'keep1');
         SAVE TRAN sp1;
         INSERT INTO xdb2.dbo.t2 VALUES (20, 'drop2');
         SAVE TRAN sp2;
         INSERT INTO dbo.t1 VALUES (11, 'drop1');
         INSERT INTO xdb2.dbo.t2 VALUES (21, 'drop2b');
         ROLLBACK TRAN sp2;
         INSERT INTO xdb2.dbo.t2 VALUES (22, 'drop2c');
         ROLLBACK TRAN sp1;
         COMMIT;",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT id FROM xdb1.dbo.t1 ORDER BY id"), ["1", "10"]);
    assert_eq!(rows(&mut s, "SELECT id FROM xdb2.dbo.t2 ORDER BY id"), ["2"]);

    // 3. USE other_db inside an active transaction (ROLLBACK, SAVEPOINT, DDL + second session visibility)
    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         INSERT INTO dbo.t1 VALUES (30, 'rb1');
         USE xdb2;
         INSERT INTO dbo.t2 VALUES (30, 'rb2');",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT DB_NAME(), @@TRANCOUNT"), ["xdb2|1"]);
    s.execute_batch("ROLLBACK").unwrap();
    assert_eq!(rows(&mut s, "SELECT DB_NAME(), @@TRANCOUNT"), ["xdb2|0"]);
    assert_eq!(rows(&mut s, "SELECT id FROM xdb1.dbo.t1 ORDER BY id"), ["1", "10"]);
    assert_eq!(rows(&mut s, "SELECT id FROM xdb2.dbo.t2 ORDER BY id"), ["2"]);

    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         CREATE TABLE dbo.ddl1(a INT);
         INSERT INTO dbo.ddl1 VALUES (100);
         SAVE TRAN sp_use;
         USE xdb2;
         CREATE TABLE dbo.ddl2(b INT);
         INSERT INTO dbo.ddl2 VALUES (200);
         INSERT INTO xdb1.dbo.ddl1 VALUES (101);
         ROLLBACK TRAN sp_use;
         COMMIT;",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT DB_NAME(), @@TRANCOUNT"), ["xdb2|0"]);
    // Verify from a completely independent second session that schema & data match on both DBs.
    let mut s2 = engine.open_session("xdb1", "sa").unwrap();
    assert_eq!(rows(&mut s2, "SELECT a FROM dbo.ddl1 ORDER BY a"), ["100"]);
    assert_eq!(rows(&mut s2, "SELECT OBJECT_ID('xdb2.dbo.ddl2')"), ["NULL"]);
    drop(s2);

    // 4. XACT_ABORT ON across databases (uncaught auto-rollback & TRY/CATCH doomed rollback)
    s.execute_batch("USE xdb1; SET XACT_ABORT ON;").unwrap();
    let err = s.execute_batch(
        "BEGIN TRAN;
         INSERT INTO dbo.t1 VALUES (40, 'ab1');
         INSERT INTO xdb2.dbo.t2 VALUES (2, 'dup_pk');",
    ).unwrap_err();
    assert_eq!(err.number, 2627);
    assert_eq!(rows(&mut s, "SELECT @@TRANCOUNT"), ["0"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb1.dbo.t1 WHERE id = 40"), ["0"]);

    let caught = rows(
        &mut s,
        "BEGIN TRY
             BEGIN TRAN;
             INSERT INTO dbo.t1 VALUES (41, 'ab2');
             INSERT INTO xdb2.dbo.t2 VALUES (41, 'ok2');
             INSERT INTO xdb2.dbo.t2 VALUES (2, 'dup_pk');
             COMMIT;
         END TRY
         BEGIN CATCH
             SELECT XACT_STATE();
             IF @@TRANCOUNT > 0 ROLLBACK;
         END CATCH",
    );
    assert_eq!(caught, ["-1"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb1.dbo.t1 WHERE id = 41"), ["0"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb2.dbo.t2 WHERE id = 41"), ["0"]);
    s.execute_batch("SET XACT_ABORT OFF;").unwrap();

    // 5. IDENTITY counter retention across cross-DB ROLLBACK
    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         INSERT INTO xdb2.dbo.tid(v) VALUES ('r1'), ('r2');
         ROLLBACK;
         INSERT INTO xdb2.dbo.tid(v) VALUES ('kept');",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT id, v FROM xdb2.dbo.tid"), ["3|kept"]);

    // 6. Uncommitted writes in db1 feeding SELECT INTO db2 and INSERT db2 SELECT db1
    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         INSERT INTO dbo.t1 VALUES (42, 'uncommitted');
         SELECT id, v INTO xdb2.dbo.copied FROM dbo.t1 WHERE id = 42;",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT id, v FROM xdb2.dbo.copied"), ["42|uncommitted"]);
    assert_eq!(
        rows(&mut s, "SELECT CASE WHEN OBJECT_ID('xdb2.dbo.copied') IS NOT NULL THEN 1 ELSE 0 END"),
        ["1"],
    );
    s.execute_batch("ROLLBACK").unwrap();
    assert_eq!(rows(&mut s, "SELECT OBJECT_ID('xdb2.dbo.copied')"), ["NULL"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb1.dbo.t1 WHERE id = 42"), ["0"]);

    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         INSERT INTO dbo.t1 VALUES (43, 'copied_ins');
         INSERT INTO xdb2.dbo.t2 SELECT id, v FROM dbo.t1 WHERE id = 43;
         COMMIT;",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT id, v FROM xdb2.dbo.t2 WHERE id = 43"), ["43|copied_ins"]);

    // 7. OBJECT_ID('tempdb..kperm') inside open transaction vs after ROLLBACK
    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         CREATE TABLE tempdb..xdb_objid(a INT);",
    ).unwrap();
    assert_eq!(
        rows(&mut s, "SELECT CASE WHEN OBJECT_ID('tempdb..xdb_objid') IS NOT NULL THEN 1 ELSE 0 END"),
        ["1"],
    );
    s.execute_batch("ROLLBACK").unwrap();
    assert_eq!(rows(&mut s, "SELECT OBJECT_ID('tempdb..xdb_objid')"), ["NULL"]);

    // 8. Session drop (disconnect) with open cross-DB transaction unwinds ALL DBs and releases locks
    {
        let mut s_drop = engine.open_session("xdb1", "sa").unwrap();
        s_drop.execute_batch(
            "BEGIN TRAN;
             INSERT INTO dbo.t1 VALUES (99, 'leak1');
             USE xdb2;
             INSERT INTO dbo.t2 VALUES (99, 'leak2');",
        ).unwrap();
    }
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb1.dbo.t1 WHERE id = 99"), ["0"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb2.dbo.t2 WHERE id = 99"), ["0"]);
    // Confirm both DBs are immediately writable by another session (no lingering locks).
    s.execute_batch("INSERT INTO xdb1.dbo.t1 VALUES (99, 'fresh1'); INSERT INTO xdb2.dbo.t2 VALUES (99, 'fresh2');").unwrap();
    assert_eq!(rows(&mut s, "SELECT v FROM xdb1.dbo.t1 WHERE id = 99"), ["fresh1"]);
    assert_eq!(rows(&mut s, "SELECT v FROM xdb2.dbo.t2 WHERE id = 99"), ["fresh2"]);

    // 9. Cross-DB JOIN read -> local write -> remote write in one transaction (no self-deadlock)
    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         SELECT t1.id FROM dbo.t1 JOIN xdb2.dbo.t2 ON t1.id = xdb2.dbo.t2.id;
         INSERT INTO dbo.t1 VALUES (201, 'join_local');
         INSERT INTO xdb2.dbo.t2 VALUES (201, 'join_remote');
         COMMIT;",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT v FROM xdb1.dbo.t1 WHERE id = 201"), ["join_local"]);
    assert_eq!(rows(&mut s, "SELECT v FROM xdb2.dbo.t2 WHERE id = 201"), ["join_remote"]);

    // Cross-DB INSERT local SELECT remote -> remote write in same tx (no self-deadlock)
    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         INSERT INTO dbo.t1 SELECT id + 1000, v FROM xdb2.dbo.t2 WHERE id = 201;
         INSERT INTO xdb2.dbo.t2 VALUES (202, 'after_cross_ins');
         COMMIT;",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT v FROM xdb1.dbo.t1 WHERE id = 1201"), ["join_remote"]);
    assert_eq!(rows(&mut s, "SELECT v FROM xdb2.dbo.t2 WHERE id = 202"), ["after_cross_ins"]);

    // Cross-DB SELECT INTO local FROM remote -> remote write in same tx + ROLLBACK
    s.execute_batch(
        "USE xdb1;
         BEGIN TRAN;
         SELECT id, v INTO dbo.local_from_remote FROM xdb2.dbo.t2 WHERE id = 201;
         INSERT INTO xdb2.dbo.t2 VALUES (203, 'after_local_into');
         ROLLBACK;",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT OBJECT_ID('xdb1.dbo.local_from_remote')"), ["NULL"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb2.dbo.t2 WHERE id = 203"), ["0"]);

    // 10. EXEC other_db.dbo.proc and EXEC(N'USE other_db') inside a transaction restore caller DB_NAME()
    s.execute_batch(
        "USE xdb2;
         GO
         CREATE PROCEDURE dbo.p_in_xdb2 AS
         BEGIN
             INSERT INTO dbo.t2 VALUES (301, 'from_p2');
             SELECT DB_NAME(), @@TRANCOUNT;
         END",
    ).unwrap();
    s.execute_batch("USE xdb1; BEGIN TRAN;").unwrap();
    assert_eq!(rows(&mut s, "EXEC xdb2.dbo.p_in_xdb2"), ["xdb2|1"]);
    assert_eq!(rows(&mut s, "SELECT DB_NAME(), @@TRANCOUNT"), ["xdb1|1"]);
    assert_eq!(
        rows(&mut s, "EXEC(N'USE xdb2; INSERT INTO dbo.t2 VALUES (302, ''from_dyn''); SELECT DB_NAME();')"),
        ["xdb2"],
    );
    assert_eq!(rows(&mut s, "SELECT DB_NAME(), @@TRANCOUNT"), ["xdb1|1"]);
    s.execute_batch("ROLLBACK").unwrap();
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb2.dbo.t2 WHERE id IN (301, 302)"), ["0"]);

    s.execute_batch("USE xdb1; BEGIN TRAN; EXEC xdb2.dbo.p_in_xdb2; EXEC(N'USE xdb2; INSERT INTO dbo.t2 VALUES (302, ''from_dyn'');'); COMMIT;").unwrap();
    assert_eq!(rows(&mut s, "SELECT DB_NAME(), @@TRANCOUNT"), ["xdb1|0"]);
    assert_eq!(rows(&mut s, "SELECT id FROM xdb2.dbo.t2 WHERE id IN (301, 302) ORDER BY id"), ["301", "302"]);

    // 11. EXECUTE AS USER = 'lowpriv' cannot escalate into another database and never loses its user context
    s.execute_batch(
        "USE xdb1;
         CREATE USER lowpriv WITHOUT LOGIN;
         GRANT SELECT ON dbo.t1 TO lowpriv;
         GRANT CREATE TABLE TO lowpriv;
         EXECUTE AS USER = 'lowpriv';",
    ).unwrap();
    assert_eq!(rows(&mut s, "SELECT USER_NAME()"), ["lowpriv"]);

    let err_ins = s.execute_batch("BEGIN TRAN; INSERT INTO xdb2.dbo.t2 SELECT id + 500, v FROM dbo.t1 WHERE id = 1;").unwrap_err();
    assert_eq!(err_ins.number, 916);
    assert_eq!(rows(&mut s, "SELECT USER_NAME()"), ["lowpriv"]);
    s.execute_batch("IF @@TRANCOUNT > 0 ROLLBACK;").unwrap();

    let err_into = s.execute_batch("BEGIN TRAN; SELECT id INTO xdb2.dbo.t_stolen FROM dbo.t1 WHERE id = 1;").unwrap_err();
    assert_eq!(err_into.number, 916);
    assert_eq!(rows(&mut s, "SELECT USER_NAME()"), ["lowpriv"]);
    s.execute_batch("IF @@TRANCOUNT > 0 ROLLBACK;").unwrap();

    let err_upd = s.execute_batch("BEGIN TRAN; UPDATE xdb2.dbo.t2 SET v = 'hacked' WHERE id = 2;").unwrap_err();
    assert_eq!(err_upd.number, 916);
    assert_eq!(rows(&mut s, "SELECT USER_NAME()"), ["lowpriv"]);
    s.execute_batch("IF @@TRANCOUNT > 0 ROLLBACK;").unwrap();

    let err_exec = s.execute_batch("BEGIN TRAN; EXEC xdb2.dbo.p_in_xdb2;").unwrap_err();
    assert_eq!(err_exec.number, 916);
    assert_eq!(rows(&mut s, "SELECT USER_NAME()"), ["lowpriv"]);
    s.execute_batch("IF @@TRANCOUNT > 0 ROLLBACK;").unwrap();

    let err_use = s.execute_batch("BEGIN TRAN; USE xdb2;").unwrap_err();
    assert_eq!(err_use.number, 916);
    assert_eq!(rows(&mut s, "SELECT DB_NAME(), USER_NAME()"), ["xdb1|lowpriv"]);
    s.execute_batch("IF @@TRANCOUNT > 0 ROLLBACK; REVERT;").unwrap();
    assert_eq!(rows(&mut s, "SELECT USER_NAME()"), ["dbo"]);
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM xdb2.dbo.t2 WHERE id = 501"), ["0"]);
    assert_eq!(rows(&mut s, "SELECT OBJECT_ID('xdb2.dbo.t_stolen')"), ["NULL"]);
}

#[test]
fn cross_db_atomic_transactions_in_memory() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    verify_cross_db_transactions(&engine);
}

#[test]
fn cross_db_atomic_transactions_on_disk() {
    let dir = std::env::temp_dir().join(format!(
        "pql-crossdb-tx-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let engine = Engine::new(Instance::open_dir(&dir).unwrap());
    verify_cross_db_transactions(&engine);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn user_tables_allocate_high_positive_object_ids_and_preserve_legacy_dbs() {
    let dir = std::env::temp_dir().join(format!(
        "pql-high-oid-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Fresh DB: user table object_ids start > 100 and all synthetic child IDs stay in 32-bit INT.
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE DATABASE oid_test; USE oid_test;").unwrap();
        s.execute_batch(
            "CREATE TABLE dbo.t1(a INT CONSTRAINT pk_t1 PRIMARY KEY, b INT CONSTRAINT df_t1 DEFAULT 1, c INT CONSTRAINT ck_t1 CHECK(c > 0));
             CREATE TABLE dbo.t2(a INT PRIMARY KEY, ref_a INT CONSTRAINT fk_t2 REFERENCES dbo.t1(a));
             CREATE SEQUENCE dbo.sq1;
             GO
             CREATE VIEW dbo.v1 AS SELECT a FROM dbo.t1;",
        ).unwrap();

        let ids = rows(
            &mut s,
            "SELECT name, object_id FROM sys.objects
             WHERE name IN ('t1', 't2', 'pk_t1', 'df_t1', 'ck_t1', 'fk_t2', 'v1', 'sq1')
             ORDER BY name",
        );
        assert_eq!(ids.len(), 8, "{ids:?}");
        let mut seen = std::collections::HashSet::new();
        for entry in &ids {
            let (name, id_str) = entry.split_once('|').unwrap();
            let id: i64 = id_str.parse().unwrap();
            assert!(id > 100, "{name} should have object_id > 100, got {id}");
            assert!(id <= i64::from(i32::MAX), "{name} should fit in SQL INT, got {id}");
            assert!(seen.insert(id), "duplicate object_id {id} for {name}");
        }
        assert_eq!(
            rows(
                &mut s,
                "SELECT OBJECT_NAME(c.object_id), c.name FROM sys.columns c
                 JOIN sys.objects o ON o.object_id = c.object_id
                 WHERE c.object_id > 100 AND o.is_ms_shipped = 0
                 ORDER BY 1, 2",
            ),
            ["t1|a", "t1|b", "t1|c", "t2|a", "t2|ref_a", "v1|a"],
        );
        // As a restricted user with SELECT on t1 only, WHERE object_id > 100 returns exact t1 columns.
        s.execute_batch("CREATE USER u_oid WITHOUT LOGIN; GRANT SELECT ON dbo.t1 TO u_oid; EXECUTE AS USER = 'u_oid';").unwrap();
        assert_eq!(
            rows(&mut s, "SELECT OBJECT_NAME(object_id), name FROM sys.columns WHERE object_id > 100 AND OBJECT_NAME(object_id) IS NOT NULL ORDER BY 1, 2"),
            ["t1|a", "t1|b", "t1|c"],
        );
        s.execute_batch("REVERT;").unwrap();
    }

    // 2. Legacy DB compatibility: simulate an existing DB with a table at object_id = 1,
    //    reopen it, verify existing object_id = 1 and its data survive intact, and verify
    //    newly created tables allocate >= 100_001.
    {
        let db_path = dir.join("oid_test.db");
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.create_collation("SQL_Latin1_General_CP1_CI_AS", |a, b| {
            a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase())
        }).unwrap();
        raw.execute_batch(
            "INSERT INTO __sys_tables (object_id, schema_id, name, physical_name, create_date, modify_date, is_user_table)
             VALUES (1, 1, 'legacy_t', 'dbo_legacy_t', '2025-01-01 00:00:00.000', '2025-01-01 00:00:00.000', 1);
             INSERT INTO __sys_columns (object_id, column_id, name, type_spec, system_type_id, max_length, precision, scale, is_nullable)
             VALUES (1, 1, 'x', 'INT', 56, 4, 10, 0, 1);
             CREATE TABLE \"dbo_legacy_t\" (\"x\" INTEGER);
             INSERT INTO \"dbo_legacy_t\" VALUES (777);
             UPDATE sqlite_sequence SET seq = 1 WHERE name = '__sys_tables';",
        ).unwrap();
        drop(raw);

        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("oid_test", "sa").unwrap();
        assert_eq!(rows(&mut s, "SELECT OBJECT_ID('dbo.legacy_t')"), ["1"]);
        assert_eq!(rows(&mut s, "SELECT x FROM dbo.legacy_t"), ["777"]);
        s.execute_batch("CREATE TABLE dbo.after_upgrade(y INT)").unwrap();
        let new_id: i64 = rows(&mut s, "SELECT OBJECT_ID('dbo.after_upgrade')")[0].parse().unwrap();
        assert!(new_id > 100_000, "new table after upgrade should have object_id > 100000, got {new_id}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
