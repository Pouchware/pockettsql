//! Writes of a database on disk go to a shared writer. They give the same
//! rows as in memory, whatever the state of the session is.
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;

const SETUP: [&str; 6] = [
    "CREATE TABLE t (id int PRIMARY KEY, v varchar(60), d datetime)",
    "CREATE FUNCTION f(@n int) RETURNS int AS BEGIN RETURN @n * 2 END",
    "CREATE FUNCTION g(@n int) RETURNS @r TABLE (x int) AS BEGIN INSERT @r VALUES (@n * 3) RETURN END",
    "INSERT t VALUES (1, 'a', '20240107'), (2, 'b', '20240108')",
    "CREATE TABLE c (a int CHECK (dbo.f(a) < 10), u varchar(60) DEFAULT USER_NAME(), k AS CAST(SESSION_CONTEXT(N'k') AS varchar(20)))",
    "CREATE TABLE e (d date CHECK (DATEPART(weekday, d) = 7), v varchar(20) CHECK (v = CAST(SESSION_CONTEXT(N'k') AS varchar(20))))",
];

const WRITES: [&str; 40] = [
    "UPDATE t SET v = dbo.f(id)",
    "INSERT t VALUES (3, dbo.f(3), NULL)",
    "INSERT t SELECT 4, x, NULL FROM g(4)",
    "DELETE t WHERE dbo.f(id) = 6",
    "SET DATEFIRST 1; UPDATE t SET v = DATEPART(weekday, d)",
    "UPDATE t SET v = DATEPART(week, d)",
    "SET DATEFORMAT dmy; UPDATE t SET d = CONVERT(varchar(10), '13/01/2024')",
    "UPDATE t SET d = '14/02/2024'",
    "SET LANGUAGE French; UPDATE t SET v = DATENAME(month, d)",
    "UPDATE t SET v = CONVERT(varchar(30), d, 100)",
    "SET LANGUAGE us_english; UPDATE t SET v = USER_NAME()",
    "UPDATE t SET v = SUSER_SNAME()",
    "UPDATE t SET v = DB_NAME()",
    "UPDATE t SET v = ORIGINAL_LOGIN()",
    "SET CONTEXT_INFO 0x0102; UPDATE t SET v = CONVERT(varchar(8), SUBSTRING(CONTEXT_INFO(), 1, 2), 2)",
    "EXEC sp_set_session_context 'k', 'value'; UPDATE t SET v = CAST(SESSION_CONTEXT(N'k') AS varchar(20))",
    "UPDATE t SET v = IIF(@@SPID = (SELECT session_id FROM sys.dm_exec_sessions WHERE session_id = @@SPID), 'own', 'other')",
    "UPDATE t SET v = @@SPID - @@SPID",
    "UPDATE t SET v = OBJECT_NAME(OBJECT_ID('t'))",
    "UPDATE t SET v = SCHEMA_NAME()",
    "UPDATE t SET v = @@TRANCOUNT",
    "UPDATE t SET v = @@ROWCOUNT",
    "UPDATE t SET v = APP_NAME()",
    "SET ANSI_WARNINGS OFF; SET ARITHABORT OFF; UPDATE t SET v = 1 / (id - 1)",
    "UPDATE t SET v = CAST(id * 300 AS tinyint)",
    "SET ANSI_WARNINGS ON; SET ARITHABORT ON; INSERT c (a) VALUES (3)",
    "INSERT c (a) VALUES (6)",
    "UPDATE c SET a = 7",
    "UPDATE c SET a = 4; UPDATE t SET v = (SELECT CONCAT(a, u, k) FROM c)",
    "INSERT e VALUES ('20240107', 'value')",
    "INSERT e VALUES ('20240106', 'value')",
    "INSERT e VALUES ('20240107', 'other')",
    "SET DATEFIRST 7; INSERT e VALUES ('20240106', 'value')",
    "UPDATE t SET v = (SELECT COUNT(*) FROM e)",
    "CREATE TABLE s (g uniqueidentifier DEFAULT NEWID(), n datetime2 DEFAULT SYSDATETIME(), x int)",
    "INSERT s (x) VALUES (1), (2), (3)",
    "UPDATE t SET v = (SELECT CONCAT(COUNT(DISTINCT g), COUNT(DISTINCT n)) FROM s)",
    "UPDATE s SET n = SYSDATETIME()",
    "UPDATE t SET v = (SELECT CONCAT(COUNT(DISTINCT g), COUNT(DISTINCT n), MIN(IIF(ABS(DATEDIFF(second, n, SYSDATETIME())) < 60, 1, 0))) FROM s)",
    "SET NUMERIC_ROUNDABORT ON; UPDATE t SET v = CAST(1.55 AS decimal(3, 1))",
];

fn exercise(engine: &Engine) -> Vec<String> {
    let mut s = engine.open_session("master", "sa").unwrap();
    // The writer is only used while another connection can wait for it.
    let _other = engine.open_session("master", "sa").unwrap();
    for sql in SETUP {
        s.execute_batch(sql).unwrap();
    }
    WRITES.iter().map(|sql| {
        let result = s.execute_batch(sql).map(drop).map_err(|e| (e.number, e.message));
        let rows = s.execute_batch("SELECT id, v, d FROM t ORDER BY id").unwrap();
        format!("{sql} => {result:?} {rows:?}")
    }).collect()
}

#[test]
fn writes_on_disk_equal_writes_in_memory() {
    let memory = exercise(&Engine::new(Instance::in_memory().unwrap()));
    let path = std::env::temp_dir().join(format!("pockettsql-writes-{}", std::process::id()));
    let disk = exercise(&Engine::new(Instance::open_dir(&path).unwrap()));
    std::fs::remove_dir_all(&path).unwrap();
    let different = memory.iter().zip(&disk).filter(|(a, b)| a != b)
        .map(|(a, b)| format!("memory {a}\n  disk {b}\n")).collect::<String>();
    assert!(different.is_empty(), "\n{different}");
}
