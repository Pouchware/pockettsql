use std::sync::{Arc, Barrier};
use std::thread;

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, ResultSet, SqlValue};

fn first_rs(outputs: Vec<ExecOutput>) -> ResultSet {
    outputs
        .into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .expect("expected at least one ResultSet")
}

fn all_rs(outputs: Vec<ExecOutput>) -> Vec<ResultSet> {
    outputs
        .into_iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .collect()
}

fn all_msgs(outputs: Vec<ExecOutput>) -> Vec<String> {
    outputs
        .into_iter()
        .filter_map(|o| match o {
            ExecOutput::Message(m) => Some(m.message),
            _ => None,
        })
        .collect()
}

#[test]
fn wave3_v071_functions_sysvars_dbcc_identity_insert_and_applock() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(Arc::clone(&instance));
    let mut sess = engine.open_session("master", "sa").unwrap();

    // 1. Setup database & schema objects
    sess.execute_batch(
        "CREATE DATABASE BfW3;
         USE BfW3;
         CREATE TABLE dbo.IdA (
             Id INT IDENTITY(1,1) PRIMARY KEY,
             Label NVARCHAR(50) NOT NULL
         );
         CREATE TABLE dbo.IdB (
             Id INT IDENTITY(10,5) PRIMARY KEY,
             Title NVARCHAR(50) NOT NULL
         );
         CREATE TABLE dbo.NoId (
             Id INT PRIMARY KEY,
             Note NVARCHAR(50) NOT NULL
         );
         CREATE INDEX IX_IdB_Title ON dbo.IdB (Title, Id);",
    )
    .unwrap();

    // 2. ERROR_LINE(): NULL outside CATCH, >= 1 inside CATCH
    let rs_err_line = caught_result(
        sess.execute_batch(
            "DECLARE @outside INT = ERROR_LINE();
             DECLARE @inside INT;
             BEGIN TRY
                 SELECT 1 / 0;
             END TRY
             BEGIN CATCH
                 SET @inside = ERROR_LINE();
             END CATCH;
             SELECT @outside AS OutLine, @inside AS InLine;",
        )
        .unwrap(),
    );
    assert!(matches!(rs_err_line.rows[0][0], SqlValue::Null));
    assert!(rs_err_line.rows[0][1].as_i64().unwrap().unwrap() >= 1);

    // 3. SQUARE() & DATEDIFF_BIG() (exceeding 32-bit INT across centuries)
    let rs_math_dt = first_rs(
        sess.execute_batch(
            "SELECT
                SQUARE(9),
                SQUARE(NULL),
                DATEDIFF_BIG(millisecond, '2000-01-01', '2100-01-01'),
                DATEDIFF_BIG(microsecond, '2000-01-01', '2050-01-01'),
                DATEDIFF_BIG(nanosecond, '2020-01-01', '2025-01-01');",
        )
        .unwrap(),
    );
    assert_eq!(rs_math_dt.rows[0][0], SqlValue::Float(81.0));
    assert!(matches!(rs_math_dt.rows[0][1], SqlValue::Null));
    let ms_100y = rs_math_dt.rows[0][2].as_i64().unwrap().unwrap();
    assert!(ms_100y > i32::MAX as i64, "ms_100y={ms_100y}");
    let us_50y = rs_math_dt.rows[0][3].as_i64().unwrap().unwrap();
    assert!(us_50y > i32::MAX as i64 * 1000, "us_50y={us_50y}");
    let ns_5y = rs_math_dt.rows[0][4].as_i64().unwrap().unwrap();
    assert!(ns_5y > 100_000_000_000_000_i64, "ns_5y={ns_5y}");

    // 4. FORMATMESSAGE string template + numeric custom message lookup
    sess.execute_batch(
        "EXEC sp_addmessage @msgnum = 56001, @severity = 16, @msgtext = N'Item %s hex=0x%X count=%d';",
    )
    .unwrap();
    let rs_fmt = first_rs(
        sess.execute_batch(
            "SELECT
                FORMATMESSAGE(N'Hi %s #%d 100%%', N'Alice', 7),
                FORMATMESSAGE(56001, N'Bolt', 255, 12),
                FORMATMESSAGE(56999, N'Missing');",
        )
        .unwrap(),
    );
    assert_eq!(rs_fmt.rows[0][0].to_display_string(), "Hi Alice #7 100%");
    assert_eq!(rs_fmt.rows[0][1].to_display_string(), "Item Bolt hex=0xFF count=12");
    assert!(matches!(rs_fmt.rows[0][2], SqlValue::Null));

    // 5. HAS_DBACCESS, USER_ID, COL_NAME, INDEX_COL, CRYPT_GEN_RANDOM
    let rs_meta = first_rs(
        sess.execute_batch(
            "SELECT
                HAS_DBACCESS(N'BfW3'),
                HAS_DBACCESS(N'NoSuchDbXYZ'),
                USER_ID(),
                USER_ID(N'dbo'),
                COL_NAME(OBJECT_ID(N'dbo.IdB'), 2),
                INDEX_COL(N'dbo.IdB', 2, 1),
                DATALENGTH(CRYPT_GEN_RANDOM(16)),
                CRYPT_GEN_RANDOM(0),
                CRYPT_GEN_RANDOM(8001);",
        )
        .unwrap(),
    );
    assert_eq!(rs_meta.rows[0][0].as_i64().unwrap(), Some(1));
    assert!(matches!(rs_meta.rows[0][1], SqlValue::Null));
    assert_eq!(rs_meta.rows[0][2].as_i64().unwrap(), Some(1));
    assert_eq!(rs_meta.rows[0][3].as_i64().unwrap(), Some(1));
    assert_eq!(rs_meta.rows[0][4].to_display_string(), "Title");
    assert_eq!(rs_meta.rows[0][5].to_display_string(), "Title");
    assert_eq!(rs_meta.rows[0][6].as_i64().unwrap(), Some(16));
    assert!(matches!(rs_meta.rows[0][7], SqlValue::Null));
    assert!(matches!(rs_meta.rows[0][8], SqlValue::Null));

    // CRYPT_GEN_RANDOM produces distinct values
    let rs_rnd = first_rs(
        sess.execute_batch("SELECT CRYPT_GEN_RANDOM(16), CRYPT_GEN_RANDOM(16);")
            .unwrap(),
    );
    assert_ne!(rs_rnd.rows[0][0], rs_rnd.rows[0][1]);

    // 6. sys.fn_helpcollations() & sys.fn_mapped_system_error_list()
    let rs_tvf = first_rs(
        sess.execute_batch(
            "SELECT
                (SELECT COUNT(*) FROM sys.fn_helpcollations() WHERE name = N'SQL_Latin1_General_CP1_CI_AS'),
                (SELECT COUNT(*) FROM sys.fn_mapped_system_error_list() WHERE sql_error_code = 1205);",
        )
        .unwrap(),
    );
    assert_eq!(rs_tvf.rows[0][0].as_i64().unwrap(), Some(1));
    assert!(rs_tvf.rows[0][1].as_i64().unwrap().unwrap() >= 1);

    // 7. APPLOCK_MODE & APPLOCK_TEST across 2 sessions
    let mut sess2 = engine.open_session("BfW3", "sa").unwrap();
    let rs_before = first_rs(
        sess.execute_batch(
            "SELECT APPLOCK_MODE(N'public', N'res_w3', N'Session'),
                    APPLOCK_TEST(N'public', N'res_w3', N'Exclusive', N'Session');",
        )
        .unwrap(),
    );
    assert_eq!(rs_before.rows[0][0].to_display_string(), "NoLock");
    assert_eq!(rs_before.rows[0][1].as_i64().unwrap(), Some(1));

    sess.execute_batch(
        "DECLARE @rc INT;
         EXEC @rc = sp_getapplock @Resource = N'res_w3', @LockMode = N'Exclusive', @LockOwner = N'Session', @LockTimeout = 0;",
    )
    .unwrap();
    let rs_held1 = first_rs(
        sess.execute_batch("SELECT APPLOCK_MODE(N'public', N'res_w3', N'Session');")
            .unwrap(),
    );
    assert_eq!(rs_held1.rows[0][0].to_display_string(), "Exclusive");
    let rs_held2 = first_rs(
        sess2
            .execute_batch(
                "SELECT APPLOCK_MODE(N'public', N'res_w3', N'Session'),
                        APPLOCK_TEST(N'public', N'res_w3', N'Shared', N'Session'),
                        APPLOCK_TEST(N'public', N'res_w3', N'Exclusive', N'Session');",
            )
            .unwrap(),
    );
    assert_eq!(rs_held2.rows[0][0].to_display_string(), "NoLock");
    assert_eq!(rs_held2.rows[0][1].as_i64().unwrap(), Some(0));
    assert_eq!(rs_held2.rows[0][2].as_i64().unwrap(), Some(0));

    sess.execute_batch(
        "EXEC sp_releaseapplock @Resource = N'res_w3', @LockOwner = N'Session';",
    )
    .unwrap();
    let rs_after = first_rs(
        sess2
            .execute_batch("SELECT APPLOCK_TEST(N'public', N'res_w3', N'Exclusive', N'Session');")
            .unwrap(),
    );
    assert_eq!(rs_after.rows[0][0].as_i64().unwrap(), Some(1));

    // 8. All 14 @@ globals
    let rs_globals = first_rs(
        sess.execute_batch(
            "SELECT
                @@CONNECTIONS, @@MAX_CONNECTIONS, @@LANGID, @@CPU_BUSY, @@IO_BUSY, @@IDLE,
                @@PACK_RECEIVED, @@PACK_SENT, @@PACKET_ERRORS, @@REMSERVER, @@TIMETICKS,
                @@TOTAL_ERRORS, @@TOTAL_READ, @@TOTAL_WRITE;",
        )
        .unwrap(),
    );
    assert_eq!(rs_globals.rows[0][1].as_i64().unwrap(), Some(32767));
    assert_eq!(rs_globals.rows[0][2].as_i64().unwrap(), Some(0));
    assert!(matches!(rs_globals.rows[0][9], SqlValue::Null));
    assert_eq!(rs_globals.rows[0][10].as_i64().unwrap(), Some(31250));

    // 9. Per-table SET IDENTITY_INSERT enforcement (Msg 544, Msg 8107, Msg 8106, Msg 1088)
    let err_544 = sess
        .execute_batch("INSERT INTO dbo.IdA (Id, Label) VALUES (77, N'fail');")
        .unwrap_err();
    assert_eq!(err_544.number, 544);

    let err_8106 = sess
        .execute_batch("SET IDENTITY_INSERT dbo.NoId ON;")
        .unwrap_err();
    assert_eq!(err_8106.number, 8106);

    let err_1088 = sess
        .execute_batch("SET IDENTITY_INSERT dbo.NoSuchTbl ON;")
        .unwrap_err();
    assert_eq!(err_1088.number, 1088);

    sess.execute_batch("SET IDENTITY_INSERT dbo.IdA ON;").unwrap();
    let err_other_tbl = sess
        .execute_batch("INSERT INTO dbo.IdB (Id, Title) VALUES (99, N'wrong_tbl');")
        .unwrap_err();
    assert_eq!(err_other_tbl.number, 544);

    let err_8107 = sess
        .execute_batch("SET IDENTITY_INSERT dbo.IdB ON;")
        .unwrap_err();
    assert_eq!(err_8107.number, 8107);

    sess.execute_batch(
        "INSERT INTO dbo.IdA (Id, Label) VALUES (77, N'explicit_ok');
         SET IDENTITY_INSERT dbo.IdA OFF;
         SET IDENTITY_INSERT dbo.IdB ON;
         INSERT INTO dbo.IdB (Id, Title) VALUES (555, N'explicit_b');
         SET IDENTITY_INSERT dbo.IdB OFF;",
    )
    .unwrap();
    let rs_ids = first_rs(
        sess.execute_batch("SELECT Id, Label FROM dbo.IdA;").unwrap(),
    );
    assert_eq!(rs_ids.rows[0][0].as_i64().unwrap(), Some(77));

    // 10. DBCC suite
    sess.execute_batch("UPDATE STATISTICS dbo.IdB;").unwrap();

    let free_msgs = all_msgs(sess.execute_batch("DBCC FREEPROCCACHE;").unwrap());
    assert!(!free_msgs.is_empty());
    let quiet_msgs = all_msgs(
        sess.execute_batch("DBCC FREEPROCCACHE WITH NO_INFOMSGS;")
            .unwrap(),
    );
    assert!(quiet_msgs.is_empty());

    let drop_msgs = all_msgs(sess.execute_batch("DBCC DROPCLEANBUFFERS;").unwrap());
    assert!(!drop_msgs.is_empty());

    let rs_uopt = first_rs(sess.execute_batch("DBCC USEROPTIONS;").unwrap());
    assert!(rs_uopt
        .rows
        .iter()
        .any(|r| r[0].to_display_string() == "ansi_nulls" && r[1].to_display_string() == "SET"));

    let stats_sets = all_rs(
        sess.execute_batch("DBCC SHOW_STATISTICS (N'dbo.IdB', IX_IdB_Title);")
            .unwrap(),
    );
    assert_eq!(stats_sets.len(), 3);
    let hist_only = all_rs(
        sess.execute_batch("DBCC SHOW_STATISTICS (N'dbo.IdB', IX_IdB_Title) WITH HISTOGRAM;")
            .unwrap(),
    );
    assert_eq!(hist_only.len(), 1);
    assert_eq!(hist_only[0].columns[0].name, "RANGE_HI_KEY");

    let ot_msgs = all_msgs(sess.execute_batch("DBCC OPENTRAN;").unwrap());
    assert!(ot_msgs[0].contains("No active open transactions"));
    let rs_ot_tbl = first_rs(
        sess.execute_batch("BEGIN TRAN; DBCC OPENTRAN(N'BfW3') WITH TABLERESULTS; ROLLBACK;")
            .unwrap(),
    );
    assert_eq!(rs_ot_tbl.rows.len(), 1);

    let rs_inp = first_rs(sess.execute_batch("DBCC INPUTBUFFER(0);").unwrap());
    assert!(rs_inp.rows[0][2].to_display_string().contains("INPUTBUFFER"));

    let rs_sd = first_rs(sess.execute_batch("DBCC SHRINKDATABASE(BfW3, 10);").unwrap());
    assert_eq!(rs_sd.columns[0].name, "DbId");
    let rs_sf = first_rs(sess.execute_batch("DBCC SHRINKFILE(1, 1);").unwrap());
    assert_eq!(rs_sf.rows[0][1].as_i64().unwrap(), Some(1));
}

#[test]
fn wave3_v071_deadlock_priority_chooses_low_victim() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(Arc::clone(&instance));
    {
        let mut setup = engine.open_session("master", "sa").unwrap();
        setup
            .execute_batch(
                "CREATE TABLE dbo.DlRows (Id INT PRIMARY KEY, V INT NOT NULL);
                 INSERT INTO dbo.DlRows VALUES (1, 10), (2, 20);",
            )
            .unwrap();
    }

    let barrier = Arc::new(Barrier::new(2));
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let e1 = Arc::clone(&engine);
    let e2 = Arc::clone(&engine);

    let t_high = thread::spawn(move || {
        let mut s = e1.open_session("master", "sa").unwrap();
        s.execute_batch(
            "SET DEADLOCK_PRIORITY HIGH;
             BEGIN TRAN;
             UPDATE dbo.DlRows SET V = 11 WHERE Id = 1;",
        )
        .unwrap();
        b1.wait();
        let res = s.execute_batch("UPDATE dbo.DlRows SET V = 21 WHERE Id = 2; COMMIT;");
        if res.is_err() {
            let _ = s.execute_batch("ROLLBACK;");
        }
        res.map(|_| ())
    });

    let t_low = thread::spawn(move || {
        let mut s = e2.open_session("master", "sa").unwrap();
        s.execute_batch(
            "SET DEADLOCK_PRIORITY LOW;
             BEGIN TRAN;
             UPDATE dbo.DlRows SET V = 22 WHERE Id = 2;",
        )
        .unwrap();
        b2.wait();
        let res = s.execute_batch("UPDATE dbo.DlRows SET V = 12 WHERE Id = 1; COMMIT;");
        if let Err(ref e) = res {
            let _ = s.execute_batch("ROLLBACK;");
            return Err(e.number);
        }
        Ok(())
    });

    let high_res = t_high.join().unwrap();
    let low_res = t_low.join().unwrap();

    assert_eq!(low_res, Err(1205), "LOW priority session must be deadlock victim");
    assert!(high_res.is_ok(), "HIGH priority session should survive deadlock, got {high_res:?}");
}

#[test]
fn wave3_v072_ddl_triggers_eventdata_alter_and_sps() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(Arc::clone(&instance));
    let mut sess = engine.open_session("master", "sa").unwrap();
    sess.execute_batch("CREATE DATABASE BfV72; USE BfV72;").unwrap();

    // 1. DML Trigger ENABLE / DISABLE + sys.triggers.is_disabled
    sess.execute_batch(
        "CREATE TABLE dbo.DmlAud (Id INT IDENTITY(1,1) PRIMARY KEY, V INT);
         CREATE TABLE dbo.DmlSrc (Id INT PRIMARY KEY, V INT);
         GO
         CREATE TRIGGER dbo.tr_DmlSrc_Ins ON dbo.DmlSrc AFTER INSERT AS
         BEGIN
             INSERT INTO dbo.DmlAud (V) SELECT V FROM inserted;
         END;",
    )
    .unwrap();
    sess.execute_batch("INSERT INTO dbo.DmlSrc VALUES (1, 100);").unwrap();
    let rs_cnt1 = first_rs(sess.execute_batch("SELECT COUNT(*) FROM dbo.DmlAud;").unwrap());
    assert_eq!(rs_cnt1.rows[0][0].as_i64().unwrap(), Some(1));

    sess.execute_batch("DISABLE TRIGGER dbo.tr_DmlSrc_Ins ON dbo.DmlSrc;").unwrap();
    let rs_dis = first_rs(
        sess.execute_batch("SELECT CAST(is_disabled AS INT) FROM sys.triggers WHERE name = N'tr_DmlSrc_Ins';")
            .unwrap(),
    );
    assert_eq!(rs_dis.rows[0][0].as_i64().unwrap(), Some(1));
    sess.execute_batch("INSERT INTO dbo.DmlSrc VALUES (2, 200);").unwrap();
    let rs_cnt2 = first_rs(sess.execute_batch("SELECT COUNT(*) FROM dbo.DmlAud;").unwrap());
    assert_eq!(rs_cnt2.rows[0][0].as_i64().unwrap(), Some(1), "disabled DML trigger must not fire");

    sess.execute_batch("ENABLE TRIGGER ALL ON dbo.DmlSrc;").unwrap();
    sess.execute_batch("INSERT INTO dbo.DmlSrc VALUES (3, 300);").unwrap();
    let rs_cnt3 = first_rs(sess.execute_batch("SELECT COUNT(*) FROM dbo.DmlAud;").unwrap());
    assert_eq!(rs_cnt3.rows[0][0].as_i64().unwrap(), Some(2));

    // 2. DDL Trigger + EVENTDATA() + ROLLBACK (Msg 3609) + ON ALL SERVER
    sess.execute_batch(
        "CREATE TABLE dbo.DdlLog (Id INT IDENTITY(1,1) PRIMARY KEY, EvXml XML);
         GO
         CREATE TRIGGER tr_DdlAudit ON DATABASE FOR CREATE_TABLE, ALTER_TABLE AS
         BEGIN
             INSERT INTO dbo.DdlLog (EvXml) VALUES (EVENTDATA());
         END;
         GO
         CREATE TRIGGER tr_BlockDrop ON DATABASE FOR DROP_TABLE AS
         BEGIN
             ROLLBACK;
         END;",
    )
    .unwrap();
    sess.execute_batch("CREATE TABLE dbo.DdlTemp (A INT PRIMARY KEY);").unwrap();
    let rs_ev = first_rs(
        sess.execute_batch("SELECT EvXml.value('(/EVENT_INSTANCE/EventType)[1]', 'NVARCHAR(50)'), EvXml.value('(/EVENT_INSTANCE/ObjectName)[1]', 'NVARCHAR(50)') FROM dbo.DdlLog;")
            .unwrap(),
    );
    assert_eq!(rs_ev.rows[0][0].to_display_string(), "CREATE_TABLE");
    assert_eq!(rs_ev.rows[0][1].to_display_string(), "DdlTemp");

    let drop_err = sess.execute_batch("DROP TABLE dbo.DdlTemp;").unwrap_err();
    assert_eq!(drop_err.number, 3609);
    // Verify table still exists because DDL trigger rolled back
    let rs_still = first_rs(
        sess.execute_batch("SELECT IIF(OBJECT_ID('dbo.DdlTemp') IS NOT NULL, 1, 0) AS Kept;").unwrap(),
    );
    assert_eq!(rs_still.rows[0][0].to_display_string(), "1");

    sess.execute_batch("DISABLE TRIGGER tr_BlockDrop ON DATABASE; DROP TABLE dbo.DdlTemp;")
        .unwrap();
    sess.execute_batch(
        "CREATE TRIGGER tr_SrvAudit ON ALL SERVER FOR CREATE_TABLE AS BEGIN DECLARE @x XML = EVENTDATA(); END;
         DISABLE TRIGGER tr_SrvAudit ON ALL SERVER;
         ENABLE TRIGGER tr_SrvAudit ON ALL SERVER;
         DROP TRIGGER tr_SrvAudit ON ALL SERVER;",
    )
    .unwrap();

    // 3. ALTER SEQUENCE
    sess.execute_batch(
        "CREATE SEQUENCE dbo.SeqV72 START WITH 10 INCREMENT BY 5 MINVALUE 1 MAXVALUE 100 NO CYCLE;
         SELECT NEXT VALUE FOR dbo.SeqV72;
         ALTER SEQUENCE dbo.SeqV72 RESTART WITH 50 INCREMENT BY 10 CYCLE;",
    )
    .unwrap();
    let rs_seq = first_rs(sess.execute_batch("SELECT NEXT VALUE FOR dbo.SeqV72;").unwrap());
    assert_eq!(rs_seq.rows[0][0].as_i64().unwrap(), Some(50));
    let rs_seq2 = first_rs(sess.execute_batch("SELECT NEXT VALUE FOR dbo.SeqV72;").unwrap());
    assert_eq!(rs_seq2.rows[0][0].as_i64().unwrap(), Some(60));

    // 4. ALTER SCHEMA ... TRANSFER + ALTER USER
    sess.execute_batch(
        "CREATE SCHEMA archive72;
GO
         CREATE TABLE dbo.Movable (Id INT PRIMARY KEY, Tag NVARCHAR(20));
         INSERT INTO dbo.Movable VALUES (1, N'ok');
         ALTER SCHEMA archive72 TRANSFER dbo.Movable;",
    )
    .unwrap();
    let rs_mv = first_rs(sess.execute_batch("SELECT Tag FROM archive72.Movable;").unwrap());
    assert_eq!(rs_mv.rows[0][0].to_display_string(), "ok");
    let old_err = sess.execute_batch("SELECT * FROM dbo.Movable;").unwrap_err();
    assert_eq!(old_err.number, 208);

    sess.execute_batch(
        "CREATE USER u72 WITHOUT LOGIN;
         ALTER USER u72 WITH NAME = u72_ren, DEFAULT_SCHEMA = archive72;",
    )
    .unwrap();
    let rs_usr = first_rs(
        sess.execute_batch("SELECT name, default_schema_name FROM sys.database_principals WHERE name = N'u72_ren';")
            .unwrap(),
    );
    assert_eq!(rs_usr.rows.len(), 1);
    assert_eq!(rs_usr.rows[0][1].to_display_string(), "archive72");

    // 5. ALTER INDEX (DISABLE / REBUILD / REORGANIZE / Msg 1505 / Msg 2552 / Msg 8655)
    sess.execute_batch(
        "CREATE TABLE dbo.IdxT (Id INT NOT NULL, Code INT NOT NULL, CONSTRAINT PK_IdxT PRIMARY KEY (Id));
         CREATE UNIQUE INDEX IX_IdxT_Code ON dbo.IdxT (Code);
         INSERT INTO dbo.IdxT VALUES (1, 77);",
    )
    .unwrap();
    sess.execute_batch("ALTER INDEX IX_IdxT_Code ON dbo.IdxT DISABLE;").unwrap();
    let reorg_err = sess.execute_batch("ALTER INDEX IX_IdxT_Code ON dbo.IdxT REORGANIZE;").unwrap_err();
    assert_eq!(reorg_err.number, 2552);
    // With unique nonclustered index disabled, duplicate Code can be inserted
    sess.execute_batch("INSERT INTO dbo.IdxT VALUES (2, 77);").unwrap();
    let rebuild_err = sess.execute_batch("ALTER INDEX IX_IdxT_Code ON dbo.IdxT REBUILD;").unwrap_err();
    assert_eq!(rebuild_err.number, 1505);
    sess.execute_batch("DELETE FROM dbo.IdxT WHERE Id = 2; ALTER INDEX IX_IdxT_Code ON dbo.IdxT REBUILD; ALTER INDEX IX_IdxT_Code ON dbo.IdxT REORGANIZE;")
        .unwrap();
    // Disabled clustered index raises Msg 8655 on SELECT and DML
    sess.execute_batch("ALTER INDEX PK_IdxT ON dbo.IdxT DISABLE;").unwrap();
    let sel_err = sess.execute_batch("SELECT * FROM dbo.IdxT;").unwrap_err();
    assert_eq!(sel_err.number, 8655);
    let ins_err = sess.execute_batch("INSERT INTO dbo.IdxT VALUES (3, 99);").unwrap_err();
    assert_eq!(ins_err.number, 8655);
    sess.execute_batch("ALTER INDEX PK_IdxT ON dbo.IdxT REBUILD;").unwrap();
    let rs_ok = first_rs(sess.execute_batch("SELECT COUNT(*) FROM dbo.IdxT;").unwrap());
    assert_eq!(rs_ok.rows[0][0].as_i64().unwrap(), Some(1));

    // 6. ALTER PARTITION FUNCTION & ALTER PARTITION SCHEME
    sess.execute_batch(
        "CREATE PARTITION FUNCTION pf_v72 (INT) AS RANGE RIGHT FOR VALUES (10, 20);
         CREATE PARTITION SCHEME ps_v72 AS PARTITION pf_v72 ALL TO ([PRIMARY]);
         ALTER PARTITION SCHEME ps_v72 NEXT USED [FG2];
         ALTER PARTITION FUNCTION pf_v72() SPLIT RANGE (30);
         ALTER PARTITION FUNCTION pf_v72() MERGE RANGE (10);",
    )
    .unwrap();
    let rs_pf = first_rs(
        sess.execute_batch("SELECT fanout FROM sys.partition_functions WHERE name = N'pf_v72';")
            .unwrap(),
    );
    assert_eq!(rs_pf.rows[0][0].as_i64().unwrap(), Some(3));

    // 7. System Stored Procedures (all 15)
    let msgs_upd = all_msgs(sess.execute_batch("EXEC sp_updatestats;").unwrap());
    assert!(msgs_upd.iter().any(|m| m.contains("Statistics for all tables have been updated.")));
    let msgs_cre = all_msgs(sess.execute_batch("EXEC sp_createstats @indexonly = 'NO';").unwrap());
    assert!(msgs_cre[0].contains("Number of statistics created:"));

    let fe_tbl = all_rs(sess.execute_batch("EXEC sp_MSforeachtable N'SELECT ''?'' AS T';").unwrap());
    assert!(!fe_tbl.is_empty());
    let fe_db = all_rs(sess.execute_batch("EXEC sp_MSforeachdb N'SELECT ''?'' AS D';").unwrap());
    assert!(!fe_db.is_empty());

    let rs_fixed = first_rs(sess.execute_batch("EXEC sp_helpdbfixedrole N'db_owner';").unwrap());
    assert_eq!(rs_fixed.rows.len(), 1);
    assert_eq!(rs_fixed.rows[0][0].to_display_string(), "db_owner");

    let rs_logins = all_rs(sess.execute_batch("EXEC sp_helplogins;").unwrap());
    assert_eq!(rs_logins.len(), 2);
    assert!(!rs_logins[0].rows.is_empty());

    let rs_srvmem = first_rs(sess.execute_batch("EXEC sp_helpsrvrolemember N'sysadmin';").unwrap());
    assert!(rs_srvmem.rows.iter().any(|r| r[1].to_display_string().eq_ignore_ascii_case("sa")));

    sess.execute_batch("EXEC sp_changedbowner N'sa';").unwrap();

    sess.execute_batch(
        "EXEC sp_addlinkedserver @server = N'LS_V72', @srvproduct = N'MSSQL', @provider = N'SQLNCLI', @datasrc = N'localhost';
         EXEC sp_serveroption @server = N'LS_V72', @optname = N'rpc out', @optvalue = N'true';
         EXEC sp_addlinkedsrvlogin @rmtsrvname = N'LS_V72', @rmtuser = N'sa', @rmtpassword = N'pass';
         EXEC sp_testlinkedserver N'LS_V72';",
    )
    .unwrap();
    let rs_ls = first_rs(sess.execute_batch("EXEC sp_linkedservers;").unwrap());
    assert!(rs_ls.rows.iter().any(|r| r[0].to_display_string() == "LS_V72"));
    let rs_hs = first_rs(sess.execute_batch("EXEC sp_helpserver N'LS_V72';").unwrap());
    assert_eq!(rs_hs.rows.len(), 1);
    let rs_hl = first_rs(sess.execute_batch("EXEC sp_helplinkedsrvlogin N'LS_V72';").unwrap());
    assert_eq!(rs_hl.rows.len(), 1);
    assert_eq!(rs_hl.rows[0][3].to_display_string(), "sa");
    sess.execute_batch("EXEC sp_droplinkedsrvlogin N'LS_V72', NULL; EXEC sp_dropserver N'LS_V72';")
        .unwrap();

    sess.execute_batch("CREATE DATABASE OldDb72; EXEC sp_renamedb N'OldDb72', N'NewDb72';")
        .unwrap();
    let rs_rdb = first_rs(
        sess.execute_batch("SELECT name FROM sys.databases WHERE name = N'NewDb72';")
            .unwrap(),
    );
    assert_eq!(rs_rdb.rows.len(), 1);
}

#[test]
fn wave3_v073_analytics_2025_xml_tablesample_openrowset_exec_at_udf() {
    let instance = Instance::in_memory().unwrap();
    let bulk_dir = std::env::temp_dir().join("pockettsql_v73_bulk_test");
    let _ = std::fs::create_dir_all(&bulk_dir);
    instance.set_file_io_policy(pockettsql_catalog::FileIoPolicy {
        allow_file_io: true,
        bulk_dir: Some(bulk_dir.clone()),
        backup_dir: None,
    });
    instance.set_sql_version(pockettsql_types::SqlServerVersion::Sql2025);
    let engine = Engine::new(Arc::clone(&instance));
    let mut sess = engine.open_session("master", "sa").unwrap();
    sess.execute_batch(
        "CREATE DATABASE BfV73;
         ALTER DATABASE BfV73 SET COMPATIBILITY_LEVEL = 170;
         USE BfV73;",
    )
    .unwrap();

    // 1. PERCENTILE_CONT / PERCENTILE_DISC / APPROX_*
    sess.execute_batch(
        "CREATE TABLE dbo.EmpSal (Dept NVARCHAR(20), Sal INT);
         INSERT INTO dbo.EmpSal VALUES
           (N'Eng', 100), (N'Eng', 200), (N'Eng', 300), (N'Eng', 400),
           (N'Sales', 50), (N'Sales', 150), (N'Sales', 250);",
    )
    .unwrap();
    let rs_pct = first_rs(
        sess.execute_batch(
            "SELECT DISTINCT Dept,
                    PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY Sal) OVER (PARTITION BY Dept) AS PCont,
                    PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY Sal) OVER (PARTITION BY Dept) AS PDisc
             FROM dbo.EmpSal
             ORDER BY Dept;",
        )
        .unwrap(),
    );
    assert_eq!(rs_pct.rows.len(), 2);
    assert_eq!(rs_pct.rows[0][0].to_display_string(), "Eng");
    assert!((rs_pct.rows[0][1].to_display_string().parse::<f64>().unwrap() - 250.0).abs() < 1e-6);
    assert_eq!(rs_pct.rows[0][2].as_i64().unwrap(), Some(200));
    assert_eq!(rs_pct.rows[1][0].to_display_string(), "Sales");
    assert!((rs_pct.rows[1][1].to_display_string().parse::<f64>().unwrap() - 150.0).abs() < 1e-6);

    let rs_apx = first_rs(
        sess.execute_batch(
            "SELECT APPROX_COUNT_DISTINCT(Dept) AS Cnt,
                    APPROX_PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY Sal) AS MedCont,
                    APPROX_PERCENTILE_DISC(0.9) WITHIN GROUP (ORDER BY Sal) AS P90Disc
             FROM dbo.EmpSal;",
        )
        .unwrap(),
    );
    assert_eq!(rs_apx.rows[0][0].as_i64().unwrap(), Some(2));
    assert!((rs_apx.rows[0][1].to_display_string().parse::<f64>().unwrap() - 200.0).abs() < 1e-6);
    assert_eq!(rs_apx.rows[0][2].as_i64().unwrap(), Some(400));

    let pct_err = sess
        .execute_batch("SELECT TOP 1 PERCENTILE_CONT(1.5) WITHIN GROUP (ORDER BY Sal) OVER () FROM dbo.EmpSal;")
        .unwrap_err();
    assert_eq!(pct_err.number, 10760);

    // 2. JSON_CONTAINS / VECTOR_NORM / VECTOR_NORMALIZE / REGEXP_MATCHES / REGEXP_SPLIT_TO_TABLE
    let rs_jc = first_rs(
        sess.execute_batch(
            r#"SELECT JSON_CONTAINS(N'{"a":1,"b":{"c":2}}', N'{"b":{"c":2}}') AS H1,
                      JSON_CONTAINS(N'{"a":1,"b":{"c":2}}', N'{"c":9}') AS H0,
                      JSON_CONTAINS(N'{"a":[10,20,30]}', N'20', N'$.a') AS HArr;"#,
        )
        .unwrap(),
    );
    assert_eq!(rs_jc.rows[0][0].to_display_string(), "1");
    assert_eq!(rs_jc.rows[0][1].to_display_string(), "0");
    assert_eq!(rs_jc.rows[0][2].to_display_string(), "1");

    let rs_vec = first_rs(
        sess.execute_batch(
            "SELECT VECTOR_NORM(CAST(N'[3,4,0]' AS VECTOR(3)), N'norm2') AS N2,
                    VECTOR_NORM(CAST(N'[3,-4,0]' AS VECTOR(3)), N'norm1') AS N1,
                    VECTOR_NORM(CAST(N'[3,-7,2]' AS VECTOR(3)), N'norminf') AS NInf,
                    VECTOR_DISTANCE(N'euclidean', VECTOR_NORMALIZE(CAST(N'[3,4]' AS VECTOR(2)), N'norm2'), CAST(N'[0,0]' AS VECTOR(2))) AS UnitLen;",
        )
        .unwrap(),
    );
    assert!((rs_vec.rows[0][0].to_display_string().parse::<f64>().unwrap() - 5.0).abs() < 1e-6);
    assert!((rs_vec.rows[0][1].to_display_string().parse::<f64>().unwrap() - 7.0).abs() < 1e-6);
    assert!((rs_vec.rows[0][2].to_display_string().parse::<f64>().unwrap() - 7.0).abs() < 1e-6);
    assert!((rs_vec.rows[0][3].to_display_string().parse::<f64>().unwrap() - 1.0).abs() < 1e-6);

    let rs_rm = first_rs(
        sess.execute_batch(
            "SELECT match_id, start_position, end_position, match_value
             FROM REGEXP_MATCHES(N'id=42, id=99', N'(\\d+)', N'c')
             ORDER BY match_id;",
        )
        .unwrap(),
    );
    assert_eq!(rs_rm.rows.len(), 2);
    assert_eq!(rs_rm.rows[0][0].as_i64().unwrap(), Some(1));
    assert_eq!(rs_rm.rows[0][1].as_i64().unwrap(), Some(4));
    assert_eq!(rs_rm.rows[0][3].to_display_string(), "42");
    assert_eq!(rs_rm.rows[1][3].to_display_string(), "99");

    let rs_rs = first_rs(
        sess.execute_batch(
            "SELECT value, ordinal FROM REGEXP_SPLIT_TO_TABLE(N'alpha,beta;gamma', N'[,;]') ORDER BY ordinal;",
        )
        .unwrap(),
    );
    assert_eq!(rs_rs.rows.len(), 3);
    assert_eq!(rs_rs.rows[0][0].to_display_string(), "alpha");
    assert_eq!(rs_rs.rows[2][1].as_i64().unwrap(), Some(3));

    // 3. WITH XMLNAMESPACES (standalone & combined with CTE)
    let rs_xml = first_rs(
        sess.execute_batch(
            "WITH XMLNAMESPACES ('http://example.com/v1' AS ns)
             SELECT 1 AS Id, N'Ada' AS Name FOR XML PATH('Emp'), ROOT('Emps');",
        )
        .unwrap(),
    );
    let xml_s = rs_xml.rows[0][0].to_display_string();
    assert!(xml_s.contains("xmlns:ns=\"http://example.com/v1\""), "xml={xml_s}");

    let rs_xml_def = first_rs(
        sess.execute_batch(
            "WITH XMLNAMESPACES (DEFAULT 'http://def.example'),
                  c AS (SELECT 7 AS K)
             SELECT K FROM c FOR XML PATH('Item');",
        )
        .unwrap(),
    );
    let xml_def = rs_xml_def.rows[0][0].to_display_string();
    assert!(xml_def.contains("xmlns=\"http://def.example\""), "xml_def={xml_def}");

    // 4. TABLESAMPLE REPEATABLE
    sess.execute_batch(
        "CREATE TABLE dbo.SampleSrc (Id INT PRIMARY KEY, V INT);
         ;WITH N AS (SELECT 1 AS i UNION ALL SELECT i + 1 FROM N WHERE i < 40)
         INSERT INTO dbo.SampleSrc SELECT i, i * 2 FROM N;",
    )
    .unwrap();
    let rs_ts1 = first_rs(
        sess.execute_batch(
            "SELECT Id FROM dbo.SampleSrc TABLESAMPLE SYSTEM (50 PERCENT) REPEATABLE (99) ORDER BY Id;",
        )
        .unwrap(),
    );
    let rs_ts2 = first_rs(
        sess.execute_batch(
            "SELECT Id FROM dbo.SampleSrc TABLESAMPLE SYSTEM (50 PERCENT) REPEATABLE (99) ORDER BY Id;",
        )
        .unwrap(),
    );
    assert_eq!(rs_ts1.rows, rs_ts2.rows, "REPEATABLE seed must be deterministic");
    assert!(!rs_ts1.rows.is_empty() && rs_ts1.rows.len() < 40);

    let rs_ts_rows = first_rs(
        sess.execute_batch("SELECT Id FROM dbo.SampleSrc TABLESAMPLE (5 ROWS) REPEATABLE (7);")
            .unwrap(),
    );
    assert_eq!(rs_ts_rows.rows.len(), 5);

    // 5. OPENROWSET(BULK ...)
    let clob_path = bulk_dir.join("hello.txt");
    std::fs::write(&clob_path, "hello openrowset").unwrap();
    let rs_clob = first_rs(
        sess.execute_batch(&format!(
            "SELECT BulkColumn FROM OPENROWSET(BULK '{}', SINGLE_CLOB) AS b;",
            clob_path.display()
        ))
        .unwrap(),
    );
    assert_eq!(rs_clob.rows[0][0].to_display_string(), "hello openrowset");
    let rs_blob = first_rs(
        sess.execute_batch(&format!(
            "SELECT DATALENGTH(BulkColumn) FROM OPENROWSET(BULK '{}', SINGLE_BLOB) AS b;",
            clob_path.display()
        ))
        .unwrap(),
    );
    assert_eq!(rs_blob.rows[0][0].as_i64().unwrap(), Some(16));

    // 6. EXEC (...) AT [LinkedServer]
    sess.execute_batch(
        "EXEC sp_addlinkedserver @server = N'LS_V73', @srvproduct = N'MSSQL', @provider = N'SQLNCLI', @datasrc = N'localhost', @catalog = N'BfV73';",
    )
    .unwrap();
    let rs_at = first_rs(
        sess.execute_batch("EXEC (N'SELECT ? + ? AS SumV, ? AS Tag', 10, 32, N'ok') AT LS_V73;")
            .unwrap(),
    );
    assert_eq!(rs_at.rows[0][0].as_i64().unwrap(), Some(42));
    assert_eq!(rs_at.rows[0][1].to_display_string(), "ok");
    let at_err = sess
        .execute_batch("EXEC (N'SELECT 1') AT MissingServer;")
        .unwrap_err();
    assert_eq!(at_err.number, 7202);

    // 7. Scalar UDF Depth: TableType, UPDATE @t, DELETE @t WHERE, local CURSOR
    sess.execute_batch(
        "CREATE TYPE dbo.PairList73 AS TABLE (K INT, V INT);
         GO
         CREATE FUNCTION dbo.udf_TableAndCursor(@factor INT) RETURNS INT AS
         BEGIN
             DECLARE @t dbo.PairList73;
             INSERT INTO @t VALUES (1, 2), (2, 5), (3, 4);
             UPDATE @t SET V = V * @factor WHERE K >= 2;
             DELETE FROM @t WHERE K = 2;
             DECLARE @acc INT = 0, @cur_v INT;
             DECLARE c CURSOR FOR SELECT V FROM @t;
             OPEN c;
             FETCH NEXT FROM c INTO @cur_v;
             WHILE @@FETCH_STATUS = 0
             BEGIN
                 SET @acc += @cur_v;
                 FETCH NEXT FROM c INTO @cur_v;
             END;
             CLOSE c;
             DEALLOCATE c;
             RETURN @acc;
         END;",
    )
    .unwrap();
    let rs_udf = first_rs(
        sess.execute_batch("SELECT dbo.udf_TableAndCursor(10) AS Res;")
            .unwrap(),
    );
    // K=1 -> V=2; K=2 deleted; K=3 -> V=4*10=40 => total 42
    assert_eq!(rs_udf.rows[0][0].as_i64().unwrap(), Some(42));
    let _ = std::fs::remove_dir_all(&bulk_dir);
}

#[test]
fn wave3_v074_crypto_approle_catalog_sps_and_tds() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(Arc::clone(&instance));
    let mut sess = engine.open_session("master", "sa").unwrap();

    sess.execute_batch("CREATE DATABASE BfV74; USE BfV74;").unwrap();

    // 1. Symmetric & Asymmetric Keys + Certificates + Crypto UDFs
    sess.execute_batch(
        r#"
        CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'Master!Pwd74';
        CREATE CERTIFICATE CertV74 WITH SUBJECT = 'Wave74 Signing';
        CREATE CERTIFICATE CertOther74 WITH SUBJECT = 'Wrong Cert';
        CREATE SYMMETRIC KEY SymV74 WITH ALGORITHM = AES_256 ENCRYPTION BY CERTIFICATE CertV74;
        CREATE SYMMETRIC KEY SymPwd74 WITH ALGORITHM = AES_128 ENCRYPTION BY PASSWORD = 'Sym!Pwd74';
        CREATE ASYMMETRIC KEY AsymV74 WITH ALGORITHM = RSA_2048;
        "#,
    )
    .unwrap();

    let rs_ids = first_rs(
        sess.execute_batch(
            "SELECT CERT_ID('CertV74') AS Cid, ASYMKEY_ID('AsymV74') AS Aid, DATALENGTH(KEY_GUID('SymV74')) AS GBytes;",
        )
        .unwrap(),
    );
    assert!(rs_ids.rows[0][0].as_i64().unwrap().is_some());
    assert!(rs_ids.rows[0][1].as_i64().unwrap().is_some());
    assert_eq!(rs_ids.rows[0][2].as_i64().unwrap(), Some(16));

    // Wrong cert fails decrypt with 15466
    let wrong_cert_err = sess
        .execute_batch("OPEN SYMMETRIC KEY SymV74 DECRYPTION BY CERTIFICATE CertOther74;")
        .unwrap_err();
    assert_eq!(wrong_cert_err.number, 15466);

    // Wrong password fails decrypt with 15466
    let wrong_pw_err = sess
        .execute_batch("OPEN SYMMETRIC KEY SymPwd74 DECRYPTION BY PASSWORD = 'Wrong';")
        .unwrap_err();
    assert_eq!(wrong_pw_err.number, 15466);

    // Open with right cert & encrypt/decrypt round-trip + AAD check + CLOSE
    let rs_enc = first_rs(
        sess.execute_batch(
            r#"
            OPEN SYMMETRIC KEY SymV74 DECRYPTION BY CERTIFICATE CertV74;
            DECLARE @ct VARBINARY(8000) = ENCRYPTBYKEY(KEY_GUID('SymV74'), 'SecretPayload74');
            DECLARE @ct_aad VARBINARY(8000) = ENCRYPTBYKEY(KEY_GUID('SymV74'), 'AuthPayload74', 1, 'Ctx99');
            SELECT CONVERT(VARCHAR(100), DECRYPTBYKEY(@ct)) AS Pt1,
                   CONVERT(VARCHAR(100), DECRYPTBYKEY(@ct_aad, 1, 'Ctx99')) AS PtAadOk,
                   DECRYPTBYKEY(@ct_aad, 1, 'BadCtx') AS PtAadBad;
            CLOSE SYMMETRIC KEY SymV74;
            "#,
        )
        .unwrap(),
    );
    assert_eq!(rs_enc.rows[0][0].to_display_string(), "SecretPayload74");
    assert_eq!(rs_enc.rows[0][1].to_display_string(), "AuthPayload74");
    assert!(rs_enc.rows[0][2].is_null(), "wrong AAD must fail decryption");

    // Re-encrypt & close -> DecryptByKey must return NULL once closed
    let rs_closed = first_rs(
        sess.execute_batch(
            r#"
            OPEN SYMMETRIC KEY SymPwd74 DECRYPTION BY PASSWORD = 'Sym!Pwd74';
            DECLARE @b VARBINARY(8000) = ENCRYPTBYKEY(KEY_GUID('SymPwd74'), 'ClosedCheck');
            CLOSE ALL SYMMETRIC KEYS;
            SELECT DECRYPTBYKEY(@b) AS AfterClose;
            "#,
        )
        .unwrap(),
    );
    assert!(rs_closed.rows[0][0].is_null());

    // SIGNBYCERT + VERIFYSIGNEDBYCERT
    let rs_sig = first_rs(
        sess.execute_batch(
            r#"
            DECLARE @cid INT = CERT_ID('CertV74');
            DECLARE @sig VARBINARY(8000) = SIGNBYCERT(@cid, 'SignMe74');
            SELECT VERIFYSIGNEDBYCERT(@cid, 'SignMe74', @sig) AS ValidSig,
                   VERIFYSIGNEDBYCERT(@cid, 'Tampered74', @sig) AS BadSig;
            "#,
        )
        .unwrap(),
    );
    assert_eq!(rs_sig.rows[0][0].as_i64().unwrap(), Some(1));
    assert_eq!(rs_sig.rows[0][1].as_i64().unwrap(), Some(0));

    // Check sys.symmetric_keys and sys.asymmetric_keys
    let rs_sym_view = first_rs(
        sess.execute_batch("SELECT name, key_length FROM sys.symmetric_keys WHERE name = 'SymV74';")
            .unwrap(),
    );
    assert_eq!(rs_sym_view.rows.len(), 1);
    assert_eq!(rs_sym_view.rows[0][1].as_i64().unwrap(), Some(256));

    // 2. Application Roles & sp_setapprole / sp_unsetapprole
    sess.execute_batch(
        r#"
        CREATE SCHEMA Sales74;
GO
        CREATE APPLICATION ROLE AppSales74 WITH PASSWORD = 'Role!Pwd1', DEFAULT_SCHEMA = Sales74;
        "#,
    )
    .unwrap();
    let dup_role = sess
        .execute_batch("CREATE APPLICATION ROLE AppSales74 WITH PASSWORD = 'x';")
        .unwrap_err();
    assert_eq!(dup_role.number, 15023);

    sess.execute_batch("ALTER APPLICATION ROLE AppSales74 WITH PASSWORD = 'Role!Pwd2';")
        .unwrap();
    let bad_pw = sess
        .execute_batch("EXEC sp_setapprole @rolename = N'AppSales74', @password = N'Role!Pwd1';")
        .unwrap_err();
    assert_eq!(bad_pw.number, 15421);

    let rs_app = first_rs(
        sess.execute_batch(
            r#"
            DECLARE @ck VARBINARY(8000);
            EXEC sp_setapprole @rolename = N'AppSales74', @password = N'Role!Pwd2', @fCreateCookie = 1, @cookie = @ck OUTPUT;
            DECLARE @active NVARCHAR(128) = USER_NAME();
            EXEC sp_unsetapprole @cookie = @ck;
            SELECT @active AS ActiveRole, USER_NAME() AS RevertedUser, DATALENGTH(@ck) AS CookieBytes;
            "#,
        )
        .unwrap(),
    );
    assert_eq!(rs_app.rows[0][0].to_display_string(), "AppSales74");
    assert_eq!(rs_app.rows[0][1].to_display_string(), "dbo");
    assert_eq!(rs_app.rows[0][2].as_i64().unwrap(), Some(32));

    let bad_cookie = sess
        .execute_batch("EXEC sp_unsetapprole @cookie = 0x010203;")
        .unwrap_err();
    assert_eq!(bad_cookie.number, 15423);

    // 3. Objects to populate all new catalog views & SPs
    sess.execute_batch(
        r#"
        CREATE TYPE dbo.Phone74 FROM VARCHAR(20) NOT NULL;
        CREATE TABLE dbo.Cat74 (Id INT NOT NULL PRIMARY KEY, Code dbo.Phone74, Loc GEOMETRY);
        CREATE NONCLUSTERED INDEX IX_Cat74_Code ON dbo.Cat74 (Code);
        CREATE SPATIAL INDEX SpIdx74 ON dbo.Cat74 (Loc);
        CREATE SEQUENCE dbo.Seq74 AS BIGINT START WITH 100 INCREMENT BY 5;
        GO
        CREATE PROCEDURE dbo.usp_Echo74 @p INT, @o INT OUTPUT AS BEGIN SET @o = @p + 1; END;
        GO
        EXEC sp_addlinkedserver @server = N'LS_V74', @srvproduct = N'SQL', @provider = N'SQLNCLI', @datasrc = N'localhost', @catalog = N'BfV74';
        EXEC sp_addlinkedsrvlogin @rmtsrvname = N'LS_V74', @rmtuser = N'sa', @rmtpassword = N'pw';
        "#,
    )
    .unwrap();

    // Query ALL 37 newly added sys.* / dbo.sys* / INFORMATION_SCHEMA.* views
    let views = [
        "INFORMATION_SCHEMA.SEQUENCES",
        "INFORMATION_SCHEMA.COLUMN_DOMAIN_USAGE",
        "sys.asymmetric_keys",
        "sys.credentials",
        "sys.endpoints",
        "sys.events",
        "sys.hash_indexes",
        "sys.linked_logins",
        "sys.login_token",
        "sys.partition_parameters",
        "sys.plan_guides",
        "sys.spatial_indexes",
        "sys.spatial_index_tessellations",
        "sys.xml_indexes",
        "sys.syscolumns",
        "dbo.syscolumns",
        "sys.sysforeignkeys",
        "dbo.sysforeignkeys",
        "sys.sysindexes",
        "dbo.sysindexes",
        "sys.systypes",
        "dbo.systypes",
        "sys.syscharsets",
        "dbo.syscharsets",
        "sys.fulltext_index_columns",
        "sys.fulltext_languages",
        "sys.fulltext_stoplists",
        "sys.numbered_procedures",
        "sys.user_token",
        "sys.availability_groups",
        "sys.availability_replicas",
        "sys.database_mirroring",
        "sys.database_recovery_status",
        "sys.destination_data_spaces",
        "sys.dm_hadr_cluster",
        "sys.assembly_modules",
        "sys.assembly_types",
        "sys.database_filestream_options",
        "sys.filetables",
        "sys.filetable_system_defined_objects",
        "sys.registered_search_property_lists",
        "sys.selective_xml_index_paths",
    ];
    for v in views {
        sess.execute_batch(&format!("SELECT TOP 1 * FROM {v};"))
            .unwrap_or_else(|e| panic!("Catalog view {v} failed: {e}"));
    }

    let rs_seq = first_rs(
        sess.execute_batch("SELECT SEQUENCE_NAME FROM INFORMATION_SCHEMA.SEQUENCES WHERE SEQUENCE_NAME = 'Seq74';")
            .unwrap(),
    );
    assert_eq!(rs_seq.rows.len(), 1);
    let rs_dom = first_rs(
        sess.execute_batch("SELECT DOMAIN_NAME, COLUMN_NAME FROM INFORMATION_SCHEMA.COLUMN_DOMAIN_USAGE WHERE TABLE_NAME = 'Cat74';")
            .unwrap(),
    );
    assert_eq!(rs_dom.rows[0][0].to_display_string(), "Phone74");
    let rs_ll = first_rs(
        sess.execute_batch("SELECT remote_name FROM sys.linked_logins WHERE remote_name = 'sa';")
            .unwrap(),
    );
    assert_eq!(rs_ll.rows.len(), 1);

    // 4. All 9 remaining SPs / XPs
    assert!(!first_rs(sess.execute_batch("EXEC sp_datatype_info_100;").unwrap()).rows.is_empty());
    assert!(!first_rs(sess.execute_batch("EXEC sp_special_columns_100 @table_name = N'Cat74';").unwrap()).rows.is_empty());
    assert!(!first_rs(sess.execute_batch("EXEC sp_statistics_100 @table_name = N'Cat74';").unwrap()).rows.is_empty());
    let rs_cm = first_rs(
        sess.execute_batch("EXEC sp_columns_managed @Table = N'Cat74';")
            .unwrap(),
    );
    assert_eq!(rs_cm.rows.len(), 3);
    let rs_pm = first_rs(
        sess.execute_batch("EXEC sp_procedure_params_100_managed @procedure_name = N'usp_Echo74';")
            .unwrap(),
    );
    assert_eq!(rs_pm.rows.len(), 2);
    assert!(!first_rs(sess.execute_batch("EXEC sp_enum_oledb_providers;").unwrap()).rows.is_empty());
    let rs_ro = first_rs(sess.execute_batch("EXEC sp_oledb_ro_usrname;").unwrap());
    assert_eq!(rs_ro.rows[0][0].to_display_string(), "N");
    let rs_ir = first_rs(
        sess.execute_batch("EXEC master.dbo.xp_instance_regread N'HKEY_LOCAL_MACHINE', N'SOFTWARE\\Microsoft\\MSSQLServer', N'LoginMode';")
            .unwrap(),
    );
    assert_eq!(rs_ir.rows[0][1].as_i64().unwrap(), Some(2));
    sess.execute_batch("EXEC master.dbo.xp_qv N'2725216466', N'MSSQLSERVER';")
        .unwrap();

    // 5. ProcId 14 (SP_PREPEXECRPC) + Drop crypto/approle
    let handle_out = first_rs(
        sess.execute_rpc(pockettsql_engine::RpcCall {
            proc_name: String::new(),
            proc_id: Some(14),
            params: vec![
                pockettsql_engine::RpcParam::simple(Some("@handle".into()), SqlValue::Int(0), pockettsql_types::SqlType::Int, true),
                pockettsql_engine::RpcParam::simple(Some("@params".into()), SqlValue::String("@x INT".into()), pockettsql_types::SqlType::NVarChar(None), false),
                pockettsql_engine::RpcParam::simple(Some("@stmt".into()), SqlValue::String("SELECT @x * 2 AS Doubled".into()), pockettsql_types::SqlType::NVarChar(None), false),
                pockettsql_engine::RpcParam::simple(Some("@x".into()), SqlValue::Int(21), pockettsql_types::SqlType::Int, false),
            ],
        })
        .unwrap(),
    );
    assert_eq!(handle_out.rows[0][0].as_i64().unwrap(), Some(42));

    sess.execute_batch(
        r#"
        DROP SYMMETRIC KEY SymV74;
        DROP SYMMETRIC KEY SymPwd74;
        DROP ASYMMETRIC KEY AsymV74;
        DROP APPLICATION ROLE AppSales74;
        EXEC sp_droplinkedsrvlogin N'LS_V74', NULL;
        EXEC sp_dropserver N'LS_V74';
        "#,
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wave3_v074_live_tds_wire_tm_savepoint_and_reset() {
    use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_options};
    use pockettsql_tds::packet::{PacketType, read_tds_message, write_tds_message};
    use pockettsql_tds::prelogin::ENCRYPT_NOT_SUP;
    use pockettsql_tds::{TdsClient, TdsClientConfig, TdsEncryptMode};
    use std::net::SocketAddr;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;

    let (tds_addr, _h, srv_handle) = start_server_with_options(ServerOptions {
        addr: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        storage: ServerStorage::Memory,
        health_port: None,
        ..Default::default()
    })
    .await
    .unwrap();

    let mut cfg = TdsClientConfig::parse(&format!(
        "Server=127.0.0.1,{};User Id=sa;Password=;Encrypt=Disable",
        tds_addr.port()
    ))
    .unwrap();
    cfg.encrypt = TdsEncryptMode::Disable;
    let mut verifier = TdsClient::connect(cfg).await.unwrap();
    verifier
        .query("CREATE TABLE dbo.WireSp74 (V INT NOT NULL);")
        .await
        .unwrap();

    // Connect raw TDS socket
    let mut sock = TcpStream::connect(tds_addr).await.unwrap();
    let prelogin = vec![0x01, 0x00, 0x06, 0x00, 0x01, 0xFF, ENCRYPT_NOT_SUP];
    write_tds_message(&mut sock, PacketType::PreLogin, 0, 4096, &prelogin)
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();

    // Login7
    let mut fixed = vec![0u8; 94];
    fixed[4..8].copy_from_slice(&0x7400_0004_u32.to_le_bytes());
    fixed[8..12].copy_from_slice(&4096_u32.to_le_bytes());
    fixed[25] = 0x02;
    let mut tail = Vec::new();
    let mut append = |slot: usize, text: &str| {
        let off = (94 + tail.len()) as u16;
        let cch = text.encode_utf16().count() as u16;
        for u in text.encode_utf16() {
            tail.extend_from_slice(&u.to_le_bytes());
        }
        fixed[slot..slot + 2].copy_from_slice(&off.to_le_bytes());
        fixed[slot + 2..slot + 4].copy_from_slice(&cch.to_le_bytes());
    };
    append(36, "wire-host");
    append(40, "sa");
    append(44, "");
    append(48, "v74-wire");
    append(68, "master");
    let total = (94 + tail.len()) as u32;
    fixed[0..4].copy_from_slice(&total.to_le_bytes());
    fixed.extend_from_slice(&tail);
    write_tds_message(&mut sock, PacketType::Login7, 0, 4096, &fixed)
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();

    let all_headers = || -> Vec<u8> {
        let mut out = Vec::with_capacity(22);
        out.extend_from_slice(&22_u32.to_le_bytes());
        out.extend_from_slice(&18_u32.to_le_bytes());
        out.extend_from_slice(&2_u16.to_le_bytes());
        out.extend_from_slice(&0_u64.to_le_bytes());
        out.extend_from_slice(&1_u32.to_le_bytes());
        out
    };
    let sql_batch = |sql: &str| -> Vec<u8> {
        let mut out = all_headers();
        for u in sql.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out
    };
    let tm_pkt = |req_type: u16, sp_name: Option<&str>| -> Vec<u8> {
        let mut out = all_headers();
        out.extend_from_slice(&req_type.to_le_bytes());
        if req_type == 5 { out.push(0); } // isolation
        if let Some(sp) = sp_name {
            let utf16: Vec<u8> = sp
                .encode_utf16()
                .flat_map(|u| u.to_le_bytes())
                .collect();
            out.push(utf16.len() as u8);
            out.extend_from_slice(&utf16);
        } else {
            out.push(0);
        }
        if matches!(req_type, 0 | 7 | 8) { out.push(0); } // DTC length or flags
        out
    };

    // 1. TM_GET_DTC_ADDRESS (0) succeeds cleanly
    write_tds_message(&mut sock, PacketType::TransactionManager, 0, 4096, &tm_pkt(0, None))
        .await
        .unwrap();
    let (_, _, dtc_resp) = read_tds_message(&mut sock).await.unwrap().unwrap();
    assert!(!dtc_resp.contains(&0xAA), "TM_GET_DTC_ADDRESS must not emit Error token");

    // 2. TM_BEGIN_XACT (5) -> INSERT 10 -> TM_SAVE_XACT (9, "sp_a") -> INSERT 99 -> TM_ROLLBACK_XACT (8, "sp_a") -> TM_COMMIT_XACT (7)
    write_tds_message(&mut sock, PacketType::TransactionManager, 0, 4096, &tm_pkt(5, None))
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();

    write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &sql_batch("INSERT INTO dbo.WireSp74 VALUES (10);"))
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();

    write_tds_message(&mut sock, PacketType::TransactionManager, 0, 4096, &tm_pkt(9, Some("sp_a")))
        .await
        .unwrap();
    let (_, _, sp_resp) = read_tds_message(&mut sock).await.unwrap().unwrap();
    assert!(!sp_resp.contains(&0xAA), "TM_SAVE_XACT must succeed");

    write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &sql_batch("INSERT INTO dbo.WireSp74 VALUES (99);"))
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();

    // Invalid control messages must not commit, roll back, or publish an
    // ENVCHANGE. The valid rollback and final row check verify preservation.
    for body in [
        &[8, 0, 6, b'a', 0][..], // truncated name
        &[8, 0, 0],              // missing flags
        &[8, 0, 2, 0, 0xd8, 0], // unpaired UTF-16 surrogate
        &[7, 0, 0, 1, 4],       // incomplete chained BEGIN
        &[7, 0, 0, 2],          // reserved flags
        &[5, 0, 6, 0],          // unknown isolation
    ] {
        let mut request = all_headers();
        request.extend_from_slice(body);
        write_tds_message(&mut sock, PacketType::TransactionManager, 0, 4096, &request).await.unwrap();
        let (_, _, response) = read_tds_message(&mut sock).await.unwrap().unwrap();
        assert_eq!(response.first(), Some(&0xAA), "{body:?}");
    }

    write_tds_message(&mut sock, PacketType::TransactionManager, 0, 4096, &tm_pkt(8, Some("sp_a")))
        .await
        .unwrap();
    let (_, _, rb_resp) = read_tds_message(&mut sock).await.unwrap().unwrap();
    assert!(!rb_resp.contains(&0xAA), "TM_ROLLBACK_XACT to savepoint must succeed");
    assert!(!rb_resp.contains(&0xE3), "savepoint rollback must NOT emit ROLLBACKTXN ENVCHANGE");

    write_tds_message(&mut sock, PacketType::TransactionManager, 0, 4096, &tm_pkt(7, None))
        .await
        .unwrap();
    let _ = read_tds_message(&mut sock).await.unwrap().unwrap();

    // Each chained end must retire exactly the descriptor it replaces.
    for kind in [7, 8] {
        let mut request = all_headers();
        request.extend_from_slice(&[5, 0, 2, 0]);
        write_tds_message(&mut sock, PacketType::TransactionManager, 0, 4096, &request).await.unwrap();
        let (_, _, first) = read_tds_message(&mut sock).await.unwrap().unwrap();
        assert_eq!(&first[..5], &[0xe3, 11, 0, 8, 8]);
        let mut chain = all_headers();
        chain.extend_from_slice(&[kind, 0, 0, 1, 4, 0]);
        write_tds_message(&mut sock, PacketType::TransactionManager, 0, 4096, &chain).await.unwrap();
        let (_, _, second) = read_tds_message(&mut sock).await.unwrap().unwrap();
        assert_eq!(&second[..6], &[0xe3, 11, 0, kind + 2, 0, 8]);
        assert_eq!(&second[6..14], &first[5..13]);
        assert_eq!(&second[14..19], &first[..5]);
        assert_ne!(&second[19..27], &first[5..13]);
        write_tds_message(&mut sock, PacketType::TransactionManager, 0, 4096, &tm_pkt(8, None)).await.unwrap();
        let (_, _, end) = read_tds_message(&mut sock).await.unwrap().unwrap();
        assert_eq!(&end[6..14], &second[19..27]);
    }

    // Net depth is zero, but clients must see both transaction lifetimes.
    let sql = "BEGIN TRAN; BEGIN TRAN; COMMIT; COMMIT; BEGIN TRAN; ROLLBACK";
    write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &sql_batch(sql)).await.unwrap();
    let (_, _, changes) = read_tds_message(&mut sock).await.unwrap().unwrap();
    for (offset, end) in [(0, 9), (28, 10)] {
        assert_eq!(&changes[offset..offset+5], &[0xe3, 11, 0, 8, 8]);
        assert_eq!(&changes[offset+14..offset+20], &[0xe3, 11, 0, end, 0, 8]);
        assert_eq!(&changes[offset+5..offset+13], &changes[offset+20..offset+28]);
    }
    assert_ne!(&changes[5..13], &changes[33..41]);
    assert_eq!(&changes[56..59], &[0xfd, 0, 0]);

    for (sql, active) in [("BEGIN TRAN", 4), ("SELECT 1", 4), ("ROLLBACK", 0)] {
        write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &sql_batch(sql)).await.unwrap();
        let (_, _, reply) = read_tds_message(&mut sock).await.unwrap().unwrap();
        assert_eq!(reply[reply.len() - 13], 0xfd);
        assert_eq!(reply[reply.len() - 12] & 4, active, "{sql}");
    }

    // Child execution uses a separate result vector. Its first transaction
    // starts after the caller's first result, not at the start of the batch.
    for inner in [
        "BEGIN TRAN; SELECT 2; COMMIT",
        "EXEC sp_executesql N'BEGIN TRAN; SELECT 2; COMMIT'",
        "EXEC sp_executesql N'EXEC sp_executesql N''BEGIN TRAN; SELECT 2; COMMIT'''",
    ] {
        let sql = format!("SELECT 1; {inner}; SELECT 3");
        write_tds_message(&mut sock, PacketType::SqlBatch, 0, 4096, &sql_batch(&sql)).await.unwrap();
        let (_, _, reply) = read_tds_message(&mut sock).await.unwrap().unwrap();
        let begin = reply.windows(5).position(|b| b == [0xe3, 11, 0, 8, 8]).unwrap();
        let end = reply.windows(6).position(|b| b == [0xe3, 11, 0, 9, 0, 8]).unwrap();
        assert!(begin >= 13 && end >= begin + 27, "{sql}: {reply:?}");
        assert_eq!(&reply[begin-13..begin-11], &[0xfd, 0x11], "{sql}");
        assert_eq!(&reply[end-13..end-11], &[0xfd, 0x15], "{sql}");
        assert_eq!(reply[reply.len() - 12] & 4, 0);
    }

    let rs = verifier.query("SELECT V FROM dbo.WireSp74 ORDER BY V;").await.unwrap();
    assert_eq!(rs.rows, vec![vec![SqlValue::Int(10)]]);

    let _ = sock.shutdown().await;
    srv_handle.abort();
}

// The failed SELECT publishes its schema before control reaches CATCH.
fn caught_result(outputs: Vec<ExecOutput>) -> pockettsql_types::ResultSet {
    let mut sets = outputs.into_iter().filter_map(|out| match out {
        ExecOutput::ResultSet(rs) => Some(rs),
        _ => None,
    });
    let failed = sets.next().expect("missing failed SELECT metadata");
    assert_eq!(failed.columns.len(), 1);
    assert!(failed.rows.is_empty());
    let caught = sets.next().expect("missing handler result");
    assert!(sets.next().is_none());
    caught
}
