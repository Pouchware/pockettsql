use std::sync::Arc;
use std::time::{Duration, Instant};

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::ExecOutput;

fn extract_rows(outputs: &[ExecOutput]) -> Vec<Vec<String>> {
    outputs
        .iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .flat_map(|rs| {
            rs.rows.iter().map(|row| {
                row.iter()
                    .map(|v| {
                        if v.is_null() {
                            "NULL".to_string()
                        } else {
                            v.to_display_string()
                        }
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect()
}

#[test]
fn fulltext_search_spatial_rtree_and_sql_agent_e2e() {
    let inst = Instance::in_memory().unwrap();
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();

    // 1. Full-Text Search (FTS5 + sync triggers + CONTAINS/FREETEXT/CONTAINSTABLE/FREETEXTTABLE)
    let fts_out = sess
        .execute_batch(
            r#"
            CREATE TABLE dbo.Articles (
                Id INT NOT NULL CONSTRAINT PK_Articles PRIMARY KEY,
                Title NVARCHAR(100) NOT NULL,
                Body NVARCHAR(500) NOT NULL
            );
            INSERT INTO dbo.Articles (Id, Title, Body) VALUES
                (1, N'Rust Database Engine', N'Building an embedded SQL Server compatible engine using SQLite FTS5'),
                (2, N'Cooking Pasta', N'Boil salted water and add olive oil'),
                (3, N'T-SQL Spatial Guide', N'SQL Server geometry and geography indexing with RTree');
            CREATE FULLTEXT CATALOG FtCat AS DEFAULT;
            CREATE FULLTEXT INDEX ON dbo.Articles (Title, Body) KEY INDEX PK_Articles ON FtCat;

            SELECT Id FROM dbo.Articles WHERE CONTAINS(Body, N'SQLite AND embedded') ORDER BY Id;
            SELECT Id FROM dbo.Articles WHERE FREETEXT((Title, Body), N'spatial engine indexing') ORDER BY Id;
            SELECT [KEY] FROM CONTAINSTABLE(dbo.Articles, Title, N'Pasta') ORDER BY [RANK] DESC;
            SELECT [KEY] FROM FREETEXTTABLE(dbo.Articles, (Title, Body), N'Database Server') ORDER BY [KEY];

            INSERT INTO dbo.Articles (Id, Title, Body) VALUES (4, N'Live Sync', N'Dynamic fulltext trigger synchronization works');
            SELECT Id FROM dbo.Articles WHERE CONTAINS(Body, N'synchronization');
            DELETE FROM dbo.Articles WHERE Id = 4;
            SELECT COUNT(*) FROM dbo.Articles WHERE CONTAINS(Body, N'synchronization');

            DROP FULLTEXT INDEX ON dbo.Articles;
            DROP FULLTEXT CATALOG FtCat;
            "#,
        )
        .unwrap();

    let rows = extract_rows(&fts_out);
    assert_eq!(rows[0], vec!["1"]);
    assert!(rows.contains(&vec!["1".to_string()]));
    assert!(rows.contains(&vec!["3".to_string()]));
    assert!(rows.contains(&vec!["2".to_string()]));
    assert!(rows.contains(&vec!["4".to_string()]));
    assert_eq!(rows.last().unwrap(), &vec!["0".to_string()]);

    // 2. Spatial R*Tree index & methods
    let spatial_out = sess
        .execute_batch(
            r#"
            CREATE TABLE dbo.MapPoints (Id INT PRIMARY KEY, Shape GEOMETRY NOT NULL);
            INSERT INTO dbo.MapPoints VALUES
                (1, geometry::STPointFromText('POINT(1 2)', 0)),
                (2, geometry::STPointFromText('POINT(50 60)', 0));
            CREATE SPATIAL INDEX SX_MapPoints ON dbo.MapPoints(Shape) WITH (BOUNDING_BOX = (0, 0, 100, 100));
            INSERT INTO dbo.MapPoints VALUES (3, geometry::STPointFromText('POINT(3 4)', 0));
            SELECT Id FROM dbo.MapPoints WHERE Shape.STDistance(geometry::STPointFromText('POINT(0 0)', 0)) < 6 ORDER BY Id;
            "#,
        )
        .unwrap();
    assert_eq!(extract_rows(&spatial_out), vec![vec!["1"], vec!["3"]]);

    // 3. SQL Agent (`msdb.dbo.sp_add_job`, steps, schedules, `sp_start_job`, `sp_help_job`, history)
    let agent_out = sess
        .execute_batch(
            r#"
            CREATE TABLE dbo.AgentAudit (Id INT IDENTITY(1,1) PRIMARY KEY, Msg NVARCHAR(50));
            EXEC msdb.dbo.sp_add_job @job_name = N'NightlyAudit', @description = N'Audit job';
            EXEC msdb.dbo.sp_add_jobstep
                @job_name = N'NightlyAudit',
                @step_name = N'InsertRow',
                @subsystem = N'TSQL',
                @command = N'INSERT INTO dbo.AgentAudit (Msg) VALUES (N''ran'');',
                @database_name = N'master';
            EXEC msdb.dbo.sp_add_schedule @schedule_name = N'EveryNight', @freq_type = 4, @freq_interval = 1;
            EXEC msdb.dbo.sp_attach_schedule @job_name = N'NightlyAudit', @schedule_name = N'EveryNight';
            EXEC msdb.dbo.sp_start_job @job_name = N'NightlyAudit';
            SELECT Msg FROM dbo.AgentAudit;
            SELECT run_status FROM msdb.dbo.sysjobhistory;
            EXEC msdb.dbo.sp_help_job @job_name = N'NightlyAudit';
            EXEC msdb.dbo.sp_delete_job @job_name = N'NightlyAudit';
            SELECT COUNT(*) FROM msdb.dbo.sysjobs WHERE name = N'NightlyAudit';
            "#,
        )
        .unwrap();
    let agent_rows = extract_rows(&agent_out);
    assert_eq!(agent_rows[0], vec!["ran"]);
    assert_eq!(agent_rows[1], vec!["1"]);
    assert_eq!(agent_rows[2][1], "NightlyAudit");
    assert_eq!(agent_rows[3], vec!["0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_broker_concurrent_waitfor_receive_unblocks() {
    let dir = std::env::temp_dir().join(format!("pockettsql_sb_wait_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let inst = Instance::open_dir(&dir).unwrap();
    let engine = Engine::new(inst);

    let handle_hex = {
        let mut setup = engine.open_session("master", "sa").unwrap();
        let out = setup
            .execute_batch(
                r#"
                CREATE MESSAGE TYPE [//Async/Ping] VALIDATION = NONE;
                CREATE CONTRACT [//Async/Contract] ([//Async/Ping] SENT BY INITIATOR);
                CREATE QUEUE dbo.AsyncRecvQ;
                CREATE QUEUE dbo.AsyncSendQ;
                CREATE SERVICE [//Async/Target] ON QUEUE dbo.AsyncRecvQ ([//Async/Contract]);
                CREATE SERVICE [//Async/Init] ON QUEUE dbo.AsyncSendQ;
                DECLARE @h UNIQUEIDENTIFIER;
                BEGIN DIALOG CONVERSATION @h
                    FROM SERVICE [//Async/Init]
                    TO SERVICE N'//Async/Target'
                    ON CONTRACT [//Async/Contract]
                    WITH ENCRYPTION = OFF;
                SELECT CAST(@h AS NVARCHAR(50)) AS HandleStr;
                "#,
            )
            .unwrap();
        extract_rows(&out)[0][0].clone()
    };

    let eng_recv = Arc::clone(&engine);
    let recv_task = tokio::task::spawn_blocking(move || {
        let mut s = eng_recv.open_session("master", "sa").unwrap();
        let t0 = Instant::now();
        let out = s
            .execute_batch(
                r#"
                WAITFOR (
                    RECEIVE TOP (1) message_type_name, CAST(message_body AS NVARCHAR(100)) AS body
                    FROM dbo.AsyncRecvQ
                ), TIMEOUT 3000;
                "#,
            )
            .unwrap();
        (t0.elapsed(), extract_rows(&out))
    });

    tokio::time::sleep(Duration::from_millis(120)).await;

    let eng_send = Arc::clone(&engine);
    tokio::task::spawn_blocking(move || {
        let mut s = eng_send.open_session("master", "sa").unwrap();
        s.execute_batch(&format!(
            r#"
            DECLARE @h UNIQUEIDENTIFIER = CAST(N'{handle_hex}' AS UNIQUEIDENTIFIER);
            SEND ON CONVERSATION @h MESSAGE TYPE [//Async/Ping] (N'WakeUp');
            "#
        ))
        .unwrap();
    })
    .await
    .unwrap();

    let (elapsed, rows) = recv_task.await.unwrap();
    assert_eq!(rows, vec![vec!["//Async/Ping", "WakeUp"]]);
    assert!(
        elapsed < Duration::from_millis(2000),
        "WAITFOR RECEIVE should unblock immediately upon SEND, took {elapsed:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
