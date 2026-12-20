use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::time::Duration;

use pockettsql_server::{ServerStorage, start_server};

fn find_sqlcmd() -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    let candidates = if cfg!(windows) {
        ["sqlcmd.exe", "sqlcmd"]
    } else {
        ["sqlcmd", "sqlcmd.exe"]
    };
    for dir in std::env::split_paths(&path_var) {
        for cand in candidates {
            let full = dir.join(cand);
            if full.is_file() {
                return Some(full.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Detect Go-based `sqlcmd` (v1.x, supports `--version` and `-N disable|true`) vs
/// classic Windows ODBC `sqlcmd.exe` (where `-N` is a boolean flag with no value).
fn is_go_sqlcmd(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlcmd_end_to_end_verification() {
    let Some(sqlcmd) = find_sqlcmd() else {
        eprintln!("sqlcmd not found on PATH; skipping real sqlcmd E2E test");
        return;
    };
    let go_sqlcmd = is_go_sqlcmd(&sqlcmd);

    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let (bound, handle) = start_server(addr, ServerStorage::Memory).await.unwrap();
    let server_arg = format!("127.0.0.1,{}", bound.port());

    let run_sqlcmd = |query: String| {
        let bin = sqlcmd.clone();
        let srv = server_arg.clone();
        async move {
            let fut = tokio::task::spawn_blocking(move || {
                let mut cmd = Command::new(&bin);
                cmd.args(["-S", &srv, "-U", "sa", "-P", "TestPass123!"]);
                if go_sqlcmd {
                    cmd.args(["-N", "disable"]);
                }
                let out = cmd
                    .args(["-l", "5", "-b", "-Q", &query])
                    .stdin(Stdio::null())
                    .output()
                    .expect("failed to execute sqlcmd");
                let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).to_string();
                assert!(
                    out.status.success(),
                    "sqlcmd failed (status {:?})\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}",
                    out.status.code()
                );
                stdout
            });
            tokio::time::timeout(Duration::from_secs(15), fut)
                .await
                .expect("sqlcmd timed out")
                .expect("spawn_blocking failed")
        }
    };

    // 1. Version + DB_NAME + arithmetic
    let out1 = run_sqlcmd("SELECT @@VERSION AS Ver, DB_NAME() AS Db, 1 + 2 AS SumVal".into()).await;
    assert!(out1.contains("pockettsql"), "unexpected out1: {out1}");
    assert!(out1.contains("master"), "unexpected out1: {out1}");
    assert!(out1.contains('3'), "unexpected out1: {out1}");

    // 2. DDL + DML + OUTPUT + CI_AS + TOP/OFFSET + Procedural + sp_executesql + Tx + Catalog
    let out2 = run_sqlcmd(
        r#"
        CREATE DATABASE TestApp;
        GO
        USE TestApp;
        CREATE TABLE Users (
            Id INT IDENTITY(1,1) PRIMARY KEY,
            ExternalId UNIQUEIDENTIFIER NOT NULL,
            Name NVARCHAR(100) NOT NULL,
            Balance DECIMAL(18,2) NOT NULL,
            Active BIT NOT NULL
        );
        INSERT INTO Users (ExternalId, Name, Balance, Active)
        OUTPUT INSERTED.Id, INSERTED.Name
        VALUES (NEWID(), N'ilyas', 123.45, 1);

        SELECT Id, ExternalId, Name, Balance, Active
        FROM (SELECT TOP 10 Id, ExternalId, Name, Balance, Active
              FROM Users WHERE Name = N'ILYAS   ' ORDER BY Id) AS page
        ORDER BY Id
        OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY;

        DECLARE @x INT = 1;
        WHILE @x <= 3
        BEGIN
            SET @x = @x + 1;
        END;
        SELECT @x AS FinalX;

        EXEC sp_executesql N'SELECT Name, Balance FROM Users WHERE Balance > @minBal', N'@minBal DECIMAL(18,2)', @minBal = 100.00;

        BEGIN TRAN;
        DELETE FROM Users;
        ROLLBACK TRAN;
        SELECT COUNT(*) AS StillThere FROM Users;

        SELECT name FROM sys.tables;
        SELECT TABLE_SCHEMA, TABLE_NAME FROM INFORMATION_SCHEMA.TABLES;
        "#
        .into(),
    )
    .await;

    assert!(out2.contains("ilyas"), "missing inserted name: {out2}");
    assert!(out2.contains("123.45"), "missing decimal balance: {out2}");
    assert!(out2.contains('4'), "missing FinalX=4: {out2}");
    assert!(out2.contains("Users"), "missing sys.tables Users: {out2}");
    assert!(out2.contains("dbo"), "missing INFORMATION_SCHEMA dbo: {out2}");

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlcmd_v02_tls_and_features_e2e() {
    let Some(sqlcmd) = find_sqlcmd() else {
        eprintln!("sqlcmd not found on PATH; skipping TLS sqlcmd E2E test");
        return;
    };

    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let (bound, handle) = start_server(addr, ServerStorage::Memory).await.unwrap();
    let server_arg = format!("127.0.0.1,{}", bound.port());

    let query = r#"
        CREATE DATABASE V02App;
        GO
        USE V02App;

        CREATE TABLE Products (
            Id INT IDENTITY(1,1) PRIMARY KEY,
            Name NVARCHAR(100) NOT NULL,
            Qty INT NOT NULL,
            Rv ROWVERSION NOT NULL
        );
        INSERT INTO Products (Name, Qty) VALUES (N'Widget', 10), (N'OldGear', 3);

        CREATE TABLE #LocalNotes (Id INT PRIMARY KEY, Note NVARCHAR(50));
        INSERT INTO #LocalNotes (Id, Note) VALUES (1, N'temp_ok');
        SELECT Id, Name, Qty INTO #SnapProducts FROM Products;
        DECLARE @tv TABLE (K INT, V NVARCHAR(30));
        INSERT INTO @tv (K, V) VALUES (99, N'tblvar_ok');
        SELECT ln.Note, tv.V FROM #LocalNotes ln CROSS JOIN @tv tv;
        SELECT COUNT(*) AS SnapCnt FROM #SnapProducts;
        GO

        CREATE OR ALTER VIEW dbo.v_ActiveProducts AS
        SELECT Id, Name, Qty FROM Products WHERE Qty > 0;
        GO

        CREATE OR ALTER PROCEDURE dbo.sp_Restock
            @ProdId INT,
            @AddQty INT = 5,
            @NewQty INT OUTPUT
        AS
        BEGIN
            UPDATE Products SET Qty = Qty + @AddQty WHERE Id = @ProdId;
            SELECT @NewQty = Qty FROM Products WHERE Id = @ProdId;
            RETURN 42;
        END;
        GO

        DECLARE @nq INT = 0, @rc INT = 0;
        EXEC @rc = dbo.sp_Restock @ProdId = 1, @NewQty = @nq OUTPUT;
        SELECT @rc AS ProcRc, @nq AS UpdatedQty;

        MERGE INTO Products AS t
        USING (VALUES (1, N'Widget', 25), (3, N'Gadget', 7)) AS s(Id, Name, Qty)
        ON t.Id = s.Id
        WHEN MATCHED THEN UPDATE SET t.Qty = s.Qty
        WHEN NOT MATCHED THEN INSERT (Name, Qty) VALUES (s.Name, s.Qty)
        WHEN NOT MATCHED BY SOURCE THEN DELETE
        OUTPUT $action AS Act, INSERTED.Name AS InsName, DELETED.Name AS DelName;

        SELECT STRING_AGG(Name, N'|') WITHIN GROUP (ORDER BY Name DESC) AS AggNames FROM dbo.v_ActiveProducts;

        SELECT s.value AS SplitVal
        FROM (SELECT N'one,two,three' AS Csv) x
        CROSS APPLY STRING_SPLIT(x.Csv, N',') s;

        SELECT j.ItemName, j.CountVal
        FROM (SELECT N'[{"item":"bolt","cnt":12},{"item":"nut","cnt":24}]' AS Doc) x
        CROSS APPLY OPENJSON(x.Doc) WITH (
            ItemName NVARCHAR(50) N'$.item',
            CountVal INT N'$.cnt'
        ) j
        ORDER BY j.CountVal;

        SELECT JSON_VALUE(N'{"k":{"v":"ok_jval"}}', N'$.k.v') AS JVal, ISJSON(N'{"a":1}') AS IsOk;

        CREATE TABLE Adj (Id INT PRIMARY KEY, Bonus INT NOT NULL);
        INSERT INTO Adj (Id, Bonus) VALUES (1, 100);
        UPDATE p SET Qty = p.Qty + a.Bonus FROM Products p JOIN Adj a ON a.Id = p.Id;
        SELECT Qty AS AfterMultiUpd FROM Products WHERE Id = 1;

        DELETE p FROM Products p JOIN Adj a ON a.Id = p.Id;
        SELECT COUNT(*) AS RemainingAfterMultiDel FROM Products;

        SELECT name FROM sys.procedures;
        SELECT name FROM sys.views;
        SELECT ROUTINE_NAME FROM INFORMATION_SCHEMA.ROUTINES;
    "#
    .to_string();

    let go_sqlcmd = is_go_sqlcmd(&sqlcmd);
    let fut = tokio::task::spawn_blocking(move || {
        // Write query to a temp .sql file and pass `-i` so Windows CreateProcess
        // command-line quoting never mangles embedded JSON double-quotes.
        let sql_path = std::env::temp_dir().join(format!(
            "pockettsql_sqlcmd_v02_{}.sql",
            std::process::id()
        ));
        std::fs::write(&sql_path, &query).expect("write temp sqlcmd script");
        let mut cmd = Command::new(&sqlcmd);
        cmd.args(["-S", &server_arg, "-U", "sa", "-P", "TestPass123!", "-C", "-N"]);
        if go_sqlcmd {
            cmd.arg("true");
        }
        let out = cmd
            .args(["-l", "5", "-b", "-i"])
            .arg(&sql_path)
            .stdin(Stdio::null())
            .output()
            .expect("failed to execute encrypted sqlcmd");
        let _ = std::fs::remove_file(&sql_path);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            out.status.success(),
            "encrypted sqlcmd failed (status {:?})\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}",
            out.status.code()
        );
        stdout
    });

    let stdout = tokio::time::timeout(Duration::from_secs(15), fut)
        .await
        .expect("encrypted sqlcmd timed out")
        .expect("spawn_blocking failed");

    for expected in [
        "temp_ok",
        "tblvar_ok",
        "42",
        "15",
        "UPDATE",
        "INSERT",
        "DELETE",
        "Widget|Gadget",
        "bolt",
        "nut",
        "ok_jval",
        "125",
        "sp_Restock",
        "v_ActiveProducts",
    ] {
        assert!(
            stdout.contains(expected),
            "missing '{expected}' in encrypted sqlcmd stdout:\n{stdout}"
        );
    }

    handle.abort();
}
