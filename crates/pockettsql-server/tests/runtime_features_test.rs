use std::time::{Duration, Instant};

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::ExecOutput;

fn rows_from(outputs: &[ExecOutput]) -> Vec<Vec<String>> {
    outputs
        .iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r),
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
fn bulk_insert_from_csv_and_fts_near_formsof_isabout() {
    let inst = Instance::in_memory().unwrap();
    let engine = Engine::new(inst);
    let mut sess = engine.open_session("master", "sa").unwrap();

    // 1. BULK INSERT from temporary CSV file
    let csv_path = std::env::temp_dir().join(format!("pockettsql_bulk_{}.csv", std::process::id()));
    std::fs::write(&csv_path, "Id,Name,Price\n1,Alpha,10.50\n2,Beta,20.25\n3,Gamma,30.00\n").unwrap();
    let csv_str = csv_path.to_str().unwrap().replace('\'', "''");

    let bulk_out = sess
        .execute_batch(&format!(
            "
            CREATE TABLE dbo.BulkProducts (
                Id INT PRIMARY KEY,
                Name NVARCHAR(50) NOT NULL,
                Price DECIMAL(10, 2) NOT NULL
            );
            BULK INSERT dbo.BulkProducts FROM '{csv_str}'
            WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n', FIRSTROW = 2);
            SELECT Id, Name, CAST(Price AS NVARCHAR(20)) FROM dbo.BulkProducts ORDER BY Id;
            "
        ))
        .unwrap();
    let _ = std::fs::remove_file(&csv_path);
    assert_eq!(
        rows_from(&bulk_out),
        vec![
            vec!["1", "Alpha", "10.50"],
            vec!["2", "Beta", "20.25"],
            vec!["3", "Gamma", "30.00"],
        ]
    );

    // 2. FTS NEAR, FORMSOF(INFLECTIONAL, ...), and ISABOUT
    let fts_out = sess
        .execute_batch(
            r#"
            CREATE TABLE dbo.FtsDocs (
                Id INT PRIMARY KEY,
                Body NVARCHAR(400) NOT NULL
            );
            INSERT INTO dbo.FtsDocs VALUES
                (1, N'Rust low-code engine runs quickly near SQLite storage'),
                (2, N'Unrelated gardening article about tomatoes'),
                (3, N'Running fast queries with SQLite storage indexing');
            CREATE FULLTEXT CATALOG FtRich AS DEFAULT;
            CREATE FULLTEXT INDEX ON dbo.FtsDocs (Body) KEY INDEX PK_FtsDocs ON FtRich;

            SELECT Id FROM dbo.FtsDocs WHERE CONTAINS(Body, N'NEAR((engine, storage), 5)') ORDER BY Id;
            SELECT Id FROM dbo.FtsDocs WHERE CONTAINS(Body, N'FORMSOF(INFLECTIONAL, "running")') ORDER BY Id;
            SELECT Id FROM dbo.FtsDocs WHERE CONTAINS(Body, N'ISABOUT(engine WEIGHT(0.8), gardening WEIGHT(0.2))') ORDER BY Id;
            "#,
        )
        .unwrap();
    let fts_rows = rows_from(&fts_out);
    assert!(fts_rows.contains(&vec!["1".to_string()]));
    assert!(fts_rows.contains(&vec!["3".to_string()]));
}

#[test]
fn service_broker_activation_and_agent_background_scheduler() {
    let tmp_dir = std::env::temp_dir().join(format!("pockettsql_rt_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let inst = Instance::open_dir(&tmp_dir).unwrap();
    let engine = Engine::new(inst);
    let _scheduler_guard = engine.spawn_agent_scheduler();

    let mut sess = engine.open_session("master", "sa").unwrap();

    // 1. Service Broker QUEUE ACTIVATION procedure triggered automatically on SEND
    sess.execute_batch(
        r#"
        CREATE TABLE dbo.BrokerAudit (Id INT IDENTITY(1,1) PRIMARY KEY, Msg NVARCHAR(100));
        CREATE TABLE dbo.BrokerInbox (
            conversation_handle UNIQUEIDENTIFIER,
            message_type_name NVARCHAR(256),
            message_body VARBINARY(MAX),
            service_name NVARCHAR(512),
            service_contract_name NVARCHAR(256),
            message_sequence_number BIGINT
        );
        CREATE MESSAGE TYPE EchoMsg VALIDATION = NONE;
        CREATE CONTRACT EchoContract (EchoMsg SENT BY ANY);
        GO
        CREATE PROCEDURE dbo.usp_HandleEchoQueue AS
        BEGIN
            RECEIVE TOP (1) * FROM dbo.TargetQueue INTO dbo.BrokerInbox;
            IF EXISTS (SELECT 1 FROM dbo.BrokerInbox)
                INSERT INTO dbo.BrokerAudit (Msg) VALUES (N'activated');
        END;
        GO
        CREATE QUEUE dbo.InitQueue;
        CREATE QUEUE dbo.TargetQueue WITH STATUS = ON, ACTIVATION (STATUS = ON, PROCEDURE_NAME = dbo.usp_HandleEchoQueue, MAX_QUEUE_READERS = 1);
        CREATE SERVICE InitService ON QUEUE dbo.InitQueue (EchoContract);
        CREATE SERVICE TargetService ON QUEUE dbo.TargetQueue (EchoContract);
        DECLARE @ch UNIQUEIDENTIFIER;
        BEGIN DIALOG CONVERSATION @ch FROM SERVICE InitService TO SERVICE 'TargetService' ON CONTRACT EchoContract;
        SEND ON CONVERSATION @ch MESSAGE TYPE EchoMsg (N'ping');
        "#,
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut activated = false;
    while Instant::now() < deadline {
        let out = sess
            .execute_batch("SELECT COUNT(*) FROM dbo.BrokerAudit WHERE Msg = N'activated';")
            .unwrap();
        if rows_from(&out) == vec![vec!["1"]] {
            activated = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(activated, "Queue activation procedure did not fire in time");

    // 2. Background SQL Agent scheduler automatically runs due enabled job
    let epoch = engine.instance().db_write_epoch_handle("msdb");
    let before = epoch.load(std::sync::atomic::Ordering::Acquire);
    sess.execute_batch(
        r#"
        CREATE TABLE dbo.ScheduledAudit (Id INT IDENTITY(1,1) PRIMARY KEY, Note NVARCHAR(40));
        EXEC msdb.dbo.sp_add_job @job_name = N'AutoTickJob', @enabled = 1;
        EXEC msdb.dbo.sp_add_jobstep
            @job_name = N'AutoTickJob',
            @step_name = N'InsertTick',
            @subsystem = N'TSQL',
            @command = N'INSERT INTO dbo.ScheduledAudit (Note) VALUES (N''tick'');',
            @database_name = N'master';
        EXEC msdb.dbo.sp_add_schedule @schedule_name = N'Every1Sec', @enabled = 1, @freq_type = 4, @freq_interval = 1;
        EXEC msdb.dbo.sp_attach_schedule @job_name = N'AutoTickJob', @schedule_name = N'Every1Sec';
        "#,
    )
    .unwrap();

    assert_ne!(
        epoch.load(std::sync::atomic::Ordering::Acquire),
        before,
        "Attaching a schedule from master must notify the idle msdb poller"
    );
    let deadline2 = Instant::now() + Duration::from_secs(5);
    let mut job_ran = false;
    while Instant::now() < deadline2 {
        let out = sess
            .execute_batch("SELECT COUNT(*) FROM dbo.ScheduledAudit;")
            .unwrap();
        let rows = rows_from(&out);
        if rows.first().and_then(|r| r.first()).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0) >= 1 {
            job_ran = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(job_ran, "SQL Agent background scheduler did not execute due job");

    drop(_scheduler_guard);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn agent_discovers_schedules_created_before_scheduler_start() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut sess = engine.open_session("master", "sa").unwrap();
    sess.execute_batch(
        r#"
        CREATE TABLE dbo.StartupAudit (Id INT);
        EXEC msdb.dbo.sp_add_job @job_name = N'StartupJob', @enabled = 1;
        EXEC msdb.dbo.sp_add_jobstep
            @job_name = N'StartupJob', @step_name = N'Insert', @subsystem = N'TSQL',
            @command = N'INSERT INTO dbo.StartupAudit VALUES (1);', @database_name = N'master';
        EXEC msdb.dbo.sp_add_schedule @schedule_name = N'Once', @enabled = 1, @freq_type = 1, @freq_interval = 1;
        EXEC msdb.dbo.sp_attach_schedule @job_name = N'StartupJob', @schedule_name = N'Once';
        "#,
    )
    .unwrap();

    let _scheduler = engine.spawn_agent_scheduler();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let out = sess.execute_batch("SELECT Id FROM dbo.StartupAudit;").unwrap();
        if rows_from(&out) == [vec!["1".to_string()]] {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("SQL Agent missed a schedule that existed at startup");
}
