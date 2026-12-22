mod corpus;

use std::process::{Command, Stdio};

use corpus::{Scenario, corpus_scenarios, max_compat, min_compat};
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlServerVersion, SqlValue};

fn compatibility(version: &SqlServerVersion) -> i32 {
    match std::env::var("MSSQL_ORACLE_COMPAT") {
        Ok(value) => value.parse().expect("MSSQL_ORACLE_COMPAT must be numeric"),
        Err(_) => version.default_compat_level(),
    }
}

fn oracle_credentials() -> Option<(String, String)> {
    match (std::env::var("MSSQL_ORACLE_ADDR"), std::env::var("MSSQL_ORACLE_PASSWORD")) {
        (Ok(addr), Ok(password)) if !addr.is_empty() && !password.is_empty() => Some((addr, password)),
        (Err(_), Err(_)) if std::env::var_os("MSSQL_ORACLE_REQUIRED").is_none() => None,
        _ => panic!("Live comparisons require MSSQL_ORACLE_ADDR and MSSQL_ORACLE_PASSWORD"),
    }
}

fn database_name(prefix: &str, idx: usize) -> String {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    format!("{prefix}_{}_{nonce}_{idx}", std::process::id())
}

fn oracle_scenarios(profile: SqlServerVersion) -> Vec<Scenario> {
    let mut all = vec![
        Scenario {
            name: "boundary_duplicate_null_unique",
            setup: "CREATE TABLE UniqueNull (v INT NULL UNIQUE); INSERT INTO UniqueNull VALUES (NULL);",
            query: "BEGIN TRY INSERT INTO UniqueNull VALUES (NULL); END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH; SELECT COUNT(*) FROM UniqueNull;",
            expected_rows: vec![vec!["2627"], vec!["1"]],
        },
        Scenario {
            name: "boundary_integer_overflow",
            setup: "",
            query: "DECLARE @x INT = 2147483647; BEGIN TRY SELECT @x + 1; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH;",
            expected_rows: vec![vec!["8115"]],
        },
        Scenario {
            name: "exact_decimal_arithmetic",
            setup: "",
            query: "SELECT CAST(10.00 AS DECIMAL(18,2)) + CAST(0.15 AS DECIMAL(18,2)) AS SumDec, CAST(CAST(100.00 AS DECIMAL(18,2)) / CAST(4 AS DECIMAL(18,2)) AS DECIMAL(18,2)) AS DivDec",
            expected_rows: vec![vec!["10.15", "25.00"]],
        },
        Scenario {
            name: "ci_as_collation_and_trailing_space",
            setup: "",
            query: "SELECT CASE WHEN N'İlyas   ' = N'İLYAS' THEN 1 ELSE 0 END AS Eq",
            expected_rows: vec![vec!["1"]],
        },
        Scenario {
            name: "top_offset_fetch",
            setup: "CREATE TABLE OItems (Id INT PRIMARY KEY, V NVARCHAR(10)); INSERT INTO OItems VALUES (1, N'a'), (2, N'b'), (3, N'c'), (4, N'd');",
            query: "SELECT Id, V FROM OItems ORDER BY Id OFFSET 1 ROWS FETCH NEXT 2 ROWS ONLY",
            expected_rows: vec![vec!["2", "b"], vec!["3", "c"]],
        },
        Scenario {
            name: "string_agg_within_group_and_split",
            setup: "",
            query: "SELECT STRING_AGG(s.value, N'-') WITHIN GROUP (ORDER BY s.value DESC) AS Agg FROM STRING_SPLIT(N'x,y,z', N',') s",
            expected_rows: vec![vec!["z-y-x"]],
        },
        Scenario {
            name: "openjson_with_schema",
            setup: "",
            query: r#"SELECT j.K, j.N FROM OPENJSON(N'[{"k":"a","n":10},{"k":"b","n":20}]') WITH (K NVARCHAR(10) N'$.k', N INT N'$.n') j ORDER BY j.N"#,
            expected_rows: vec![vec!["a", "10"], vec!["b", "20"]],
        },
        Scenario {
            name: "merge_output_action",
            setup: "CREATE TABLE MTarget (Id INT PRIMARY KEY, V INT); INSERT INTO MTarget VALUES (1, 10), (2, 20);",
            query: "DECLARE @Out TABLE (Act NVARCHAR(10), InsId INT, DelId INT); MERGE INTO MTarget AS t USING (VALUES (1, 99), (3, 30)) AS s(Id, V) ON t.Id = s.Id WHEN MATCHED THEN UPDATE SET t.V = s.V WHEN NOT MATCHED THEN INSERT (Id, V) VALUES (s.Id, s.V) WHEN NOT MATCHED BY SOURCE THEN DELETE OUTPUT $action, INSERTED.Id, DELETED.Id INTO @Out; SELECT Act, InsId, DelId FROM @Out ORDER BY COALESCE(InsId, 999), COALESCE(DelId, 999);",
            expected_rows: vec![
                vec!["UPDATE", "1", "1"],
                vec!["INSERT", "3", "NULL"],
                vec!["DELETE", "NULL", "2"],
            ],
        },
        Scenario {
            name: "recursive_cte",
            setup: "",
            query: "WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 4) SELECT n FROM r ORDER BY n",
            expected_rows: vec![vec!["1"], vec!["2"], vec!["3"], vec!["4"]],
        },
        Scenario {
            name: "window_frame_and_lag",
            setup: "CREATE TABLE WData (Id INT PRIMARY KEY, V INT); INSERT INTO WData VALUES (1, 10), (2, 25), (3, 40);",
            query: "SELECT Id, SUM(V) OVER (ORDER BY Id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS WinSum, LAG(V, 1, 0) OVER (ORDER BY Id) AS PrevV FROM WData ORDER BY Id",
            expected_rows: vec![
                vec!["1", "10", "0"],
                vec!["2", "35", "10"],
                vec!["3", "65", "25"],
            ],
        },
        Scenario {
            name: "for_json_path",
            setup: "CREATE TABLE JUsers (Id INT PRIMARY KEY, Name NVARCHAR(20)); INSERT INTO JUsers VALUES (1, N'Ada');",
            query: "SELECT Id, Name AS [Profile.Name] FROM JUsers FOR JSON PATH",
            expected_rows: vec![vec![r#"[{"Id":1,"Profile":{"Name":"Ada"}}]"#]],
        },
        Scenario {
            name: "date_functions_and_convert",
            setup: "",
            query: "SELECT CONVERT(VARCHAR(10), CAST(N'2026-02-10' AS DATE), 112) AS IsoCompact, EOMONTH(N'2026-02-10') AS EoM",
            expected_rows: vec![vec!["20260210", "2026-02-28"]],
        },
        Scenario {
            name: "try_catch_error_numbers",
            setup: "CREATE TABLE ETest (Id INT PRIMARY KEY, Name NVARCHAR(20) NOT NULL); INSERT INTO ETest VALUES (1, N'A');",
            query: "BEGIN TRY INSERT INTO ETest VALUES (1, N'B'); END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS E1; END CATCH; BEGIN TRY INSERT INTO ETest VALUES (2, NULL); END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS E2; END CATCH;",
            expected_rows: vec![vec!["2627"], vec!["515"]],
        },
        Scenario {
            name: "schema_fingerprint_catalog_views",
            setup: "CREATE TABLE FpTbl (Id INT IDENTITY(1,1) PRIMARY KEY, Code NVARCHAR(40) NOT NULL DEFAULT N'X', Qty INT NOT NULL, Total AS (Qty * 2) PERSISTED); CREATE UNIQUE INDEX UQ_FpTbl_Code ON FpTbl(Code);",
            query: "SELECT COUNT(*) AS ColCnt FROM sys.columns c JOIN sys.objects o ON o.object_id = c.object_id WHERE o.type IN ('U', 'V') AND o.name = N'FpTbl' AND c.is_computed IN (0, 1) AND c.default_object_id >= 0; SELECT COUNT(*) AS DefCnt FROM sys.default_constraints WHERE OBJECT_NAME(parent_object_id) = N'FpTbl' OR definition IS NOT NULL;",
            expected_rows: vec![vec!["4"], vec!["1"]],
        },
        Scenario {
            name: "checksum_ci_as_and_checksum_agg",
            setup: "",
            query: "SELECT CASE WHEN CHECKSUM(N'abc') = CHECKSUM(N'ABC   ') THEN 1 ELSE 0 END AS CiEq, CHECKSUM_AGG(x) AS Agg FROM (VALUES (1), (2), (1)) v(x);",
            expected_rows: vec![vec!["1", "2"]],
        },
        Scenario {
            name: "json_modify_set_append_delete",
            setup: "",
            query: r#"SELECT JSON_VALUE(JSON_MODIFY(JSON_MODIFY(N'{"a":1,"tags":["x"]}', N'$.a', 2), N'append $.tags', N'y'), N'$.a') AS AVal, JSON_VALUE(JSON_MODIFY(N'{"a":1,"tags":["x"]}', N'append $.tags', N'y'), N'$.tags[1]') AS Tag2;"#,
            expected_rows: vec![vec!["2", "y"]],
        },
        Scenario {
            name: "string_split_with_ordinal",
            setup: "",
            query: "SELECT value, ordinal FROM STRING_SPLIT(N'alpha,beta,gamma', N',', 1) ORDER BY ordinal;",
            expected_rows: vec![
                vec!["alpha", "1"],
                vec!["beta", "2"],
                vec!["gamma", "3"],
            ],
        },
        Scenario {
            name: "computed_columns_and_check_constraint",
            setup: "CREATE TABLE OrdersC (Id INT PRIMARY KEY, Qty INT NOT NULL, Price DECIMAL(10,2) NOT NULL, Total AS (Qty * 10) PERSISTED, CONSTRAINT CK_Qty CHECK (Qty > 0)); INSERT INTO OrdersC (Id, Qty, Price) VALUES (1, 3, 5.50);",
            query: "SELECT Id, Total FROM OrdersC; BEGIN TRY INSERT INTO OrdersC (Id, Qty, Price) VALUES (2, 0, 1.00); END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS Err; END CATCH;",
            expected_rows: vec![vec!["1", "30"], vec!["547"]],
        },
        Scenario {
            name: "unique_index_constraint_metadata",
            setup: "CREATE TABLE Flags (Id INT CONSTRAINT PK_ExplicitFlags PRIMARY KEY, Code INT CONSTRAINT UQ_Flags UNIQUE, Token INT); CREATE UNIQUE INDEX IX_Flags ON Flags(Token) WHERE Token IS NOT NULL;",
            query: "SELECT name, CAST(is_unique AS INT), CAST(is_unique_constraint AS INT), CAST(has_filter AS INT) FROM sys.indexes WHERE object_id = OBJECT_ID('dbo.Flags') ORDER BY name;
                    SELECT name FROM sys.key_constraints WHERE parent_object_id = OBJECT_ID('dbo.Flags') ORDER BY name;
                    SELECT name FROM sys.objects WHERE parent_object_id = OBJECT_ID('dbo.Flags') AND type IN ('PK','UQ') ORDER BY name;
                    SELECT CONSTRAINT_NAME FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS WHERE TABLE_NAME = 'Flags' ORDER BY CONSTRAINT_NAME;
                    SELECT CONSTRAINT_NAME FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE WHERE TABLE_NAME = 'Flags' ORDER BY CONSTRAINT_NAME;",
            expected_rows: vec![vec!["IX_Flags","1","0","1"],vec!["PK_ExplicitFlags","1","0","0"],vec!["UQ_Flags","1","1","0"],
                vec!["PK_ExplicitFlags"],vec!["UQ_Flags"],vec!["PK_ExplicitFlags"],vec!["UQ_Flags"],
                vec!["PK_ExplicitFlags"],vec!["UQ_Flags"],vec!["PK_ExplicitFlags"],vec!["UQ_Flags"]],
        },
        Scenario {
            name: "filtered_index",
            setup: "CREATE TABLE ItemsF (Id INT PRIMARY KEY, Active BIT NOT NULL, Code NVARCHAR(20) NOT NULL); CREATE UNIQUE INDEX IX_Active_Code ON ItemsF(Code) WHERE Active = 1; INSERT INTO ItemsF VALUES (1, 0, N'DUP'), (2, 0, N'DUP'), (3, 1, N'UNQ');",
            query: "SELECT COUNT(*) FROM ItemsF;",
            expected_rows: vec![vec!["3"]],
        },
        Scenario {
            name: "sequence_create_and_next_value_for",
            setup: "CREATE SEQUENCE dbo.OrderSeq START WITH 100 INCREMENT BY 5;",
            query: "SELECT NEXT VALUE FOR dbo.OrderSeq AS S1; SELECT NEXT VALUE FOR dbo.OrderSeq AS S2;",
            expected_rows: vec![vec!["100"], vec!["105"]],
        },
        Scenario {
            name: "pivot_sales_quarters",
            setup: "CREATE TABLE PivSales (Prod NVARCHAR(10), Q NVARCHAR(4), Amt INT); INSERT INTO PivSales VALUES (N'A', N'Q1', 10), (N'A', N'Q1', 5), (N'A', N'Q2', 20), (N'B', N'Q1', 7);",
            query: "SELECT Prod, COALESCE(Q1, 0) AS Q1, COALESCE(Q2, 0) AS Q2 FROM (SELECT Prod, Q, Amt FROM PivSales) src PIVOT (SUM(Amt) FOR Q IN (Q1, Q2)) p ORDER BY Prod;",
            expected_rows: vec![vec!["A", "15", "20"], vec!["B", "7", "0"]],
        },
        Scenario {
            name: "group_by_rollup_with_grouping_fn",
            setup: "CREATE TABLE SalesR (Dept NVARCHAR(10), Amt INT); INSERT INTO SalesR VALUES (N'IT', 10), (N'IT', 20), (N'HR', 5);",
            query: "SELECT Dept, SUM(Amt) AS Total, GROUPING(Dept) AS IsTot FROM SalesR GROUP BY ROLLUP(Dept) ORDER BY IsTot, Dept;",
            expected_rows: vec![
                vec!["HR", "5", "0"],
                vec!["IT", "30", "0"],
                vec!["NULL", "35", "1"],
            ],
        },
        Scenario {
            name: "cursor_iteration_fetch_status",
            setup: "CREATE TABLE CurNums (V INT); INSERT INTO CurNums VALUES (10), (20), (30);",
            query: "DECLARE @v INT, @sum INT = 0; DECLARE c CURSOR FOR SELECT V FROM CurNums ORDER BY V; OPEN c; FETCH NEXT FROM c INTO @v; WHILE @@FETCH_STATUS = 0 BEGIN SET @sum += @v; FETCH NEXT FROM c INTO @v; END; CLOSE c; DEALLOCATE c; SELECT @sum AS SumV;",
            expected_rows: vec![vec!["60"]],
        },
        Scenario {
            name: "leading_semicolon_cte_nolock_try_cast_type_name",
            setup: "CREATE TABLE TLock (Id INT PRIMARY KEY, Name NVARCHAR(20)); INSERT INTO TLock VALUES (1, N'ok');",
            query: ";WITH c AS (SELECT Id, Name FROM TLock WITH (NOLOCK)) SELECT c.Id, TRY_CAST(N'not_an_int' AS INT) AS BadCast, TYPE_NAME(56) AS TName FROM c;",
            expected_rows: vec![vec!["1", "NULL", "int"]],
        },
    ];
    all.extend(corpus_scenarios(profile));
    all
}

fn check_scenario(
    engine: &Engine,
    idx: usize,
    sc: &Scenario,
    target_compat: i32,
    oracle: Option<&(String, String)>,
) -> Result<(), String> {
    let mut sess = engine.open_session("master", "sa").unwrap();
    let db = database_name("OracleDb", idx);
    if let Err(e) = sess.execute_batch(&format!(
        "CREATE DATABASE {db}; GO ALTER DATABASE {db} SET COMPATIBILITY_LEVEL = {target_compat}; GO USE {db};"
    )) {
        return Err(format!("[ERR-DB] {}: {e:?}", sc.name));
    }
    if !sc.setup.is_empty()
        && let Err(e) = sess.execute_batch(sc.setup)
    {
        return Err(format!("[ERR-SETUP] {}: {e:?}", sc.name));
    }
    let out = match sess.execute_batch(sc.query) {
        Ok(o) => o,
        Err(e) => {
            return Err(format!("[ERR-QUERY] {}: {e:?}", sc.name));
        }
    };
    let actual: Vec<Vec<String>> = out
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
        .collect();

    let typed: Vec<Vec<SqlValue>> = out
        .iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(&r.rows),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect();
    let expected: Vec<Vec<String>> = sc
        .expected_rows
        .iter()
        .map(|r| r.iter().map(|s| (*s).to_string()).collect())
        .collect();
    if actual != expected {
        return Err(format!(
            "[LOCAL-MISMATCH] {}\n  expected: {expected:?}\n  actual:   {actual:?}",
            sc.name
        ));
    }

    // Optional differential comparison against real SQL Server if MSSQL_ORACLE_ADDR is configured
    if let Some((addr, pass)) = oracle {
        let drop_db = format!("USE master;\nIF DB_ID(N'{db}') IS NOT NULL BEGIN ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}]; END\nGO\n");
        let full_sql = format!(
            "{drop_db}CREATE DATABASE [{db}];\nGO\nALTER DATABASE [{db}] SET COMPATIBILITY_LEVEL = {target_compat};\nGO\nUSE [{db}];\nGO\nSET NOCOUNT ON;\nGO\n{}\nGO\nPRINT '__ORACLE_BEGIN__';\nGO\n{}\nGO\nPRINT '__ORACLE_END__';\nGO\n{drop_db}",
            sc.setup, sc.query
        );
        let sql_path = std::env::temp_dir().join(format!(
            "pockettsql_oracle_{}_{idx}.sql",
            std::process::id()
        ));
        std::fs::write(&sql_path, &full_sql).expect("write oracle temp sql");
        let run = || Command::new("sqlcmd")
            .args([
                "-S",
                addr,
                "-U",
                "sa",
                "-C",
                // ODBC sqlcmd otherwise starts with QUOTED_IDENTIFIER OFF.
                "-I",
                "-b",
                "-h",
                "-1",
                "-W",
                "-s",
                "\x1f",
                "-i",
                sql_path.to_str().unwrap(),
            ])
            .env("SQLCMDPASSWORD", pass)
            .stdin(Stdio::null())
            .output()
            .expect("failed to invoke sqlcmd against MSSQL_ORACLE_ADDR");
        let mut res = run();
        // Parallel CREATE and DROP DATABASE can deadlock inside SQL Server's
        // own CDC trigger procedure. No scenario can cause that error itself.
        for _ in 0..3 {
            let stdout = String::from_utf8_lossy(&res.stdout);
            if !stdout.lines().any(|l| l.starts_with("Msg 1205,") && l.contains("Procedure sys.sp_MScdc")) {
                break;
            }
            res = run();
        }
        let _ = std::fs::remove_file(&sql_path);
        if !res.status.success() {
            let stdout = String::from_utf8_lossy(&res.stdout);
            let stderr = String::from_utf8_lossy(&res.stderr);
            return Err(format!(
                "[SQLCMD-ERR] {} (exit {:?})\n  stdout: {}\n  stderr: {}",
                sc.name,
                res.status.code(),
                stdout.trim(),
                stderr.trim()
            ));
        }
        let stdout = String::from_utf8_lossy(&res.stdout);
        let Some((_, tail)) = stdout.split_once("__ORACLE_BEGIN__") else {
            return Err(format!("[MISSING-BEGIN] {}", sc.name));
        };
        if !tail.contains("__ORACLE_END__") {
            return Err(format!("[MISSING-END] {}", sc.name));
        }
        let mut in_query = false;
        let mut oracle_rows: Vec<Vec<String>> = stdout
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .filter_map(|l| {
                if l == "__ORACLE_BEGIN__" {
                    in_query = true;
                    return None;
                }
                if l == "__ORACLE_END__" {
                    in_query = false;
                    return None;
                }
                if !in_query {
                    return None;
                }
                if l.starts_with("Changed database context to ")
                    || l.starts_with("Nonqualified transactions are being rolled back")
                    || l.starts_with("Warning: Null value is eliminated")
                    || l == "Duplicate key was ignored."
                    || l.starts_with("Caution: Changing any part of an object name")
                    || l.starts_with("Changed language setting to ")
                    || l.starts_with("Dil ayarı ")
                    || l.starts_with("Die Spracheneinstellung wurde ")
                {
                    return None;
                }
                Some(l.split('\x1f').map(|c| c.trim().to_string()).collect())
            })
            .collect();
        // ODBC sqlcmd prints numeric .5 where drivers and CONVERT give 0.5.
        // It also prints whole floats as 42.0. Undo both only for cells that
        // PocketTSQL typed accordingly.
        for (row, cells) in oracle_rows.iter_mut().enumerate() {
            for (col, cell) in cells.iter_mut().enumerate() {
                match typed.get(row).and_then(|r| r.get(col)) {
                    Some(SqlValue::Decimal(_)) => {}
                    Some(SqlValue::Float(_) | SqlValue::Real(_)) => {
                        if let Some(whole) = cell.strip_suffix(".0") {
                            *cell = whole.to_string();
                        }
                        continue;
                    }
                    _ => continue,
                }
                let (sign, digits) = cell.strip_prefix('-').map_or(("", cell.as_str()), |d| ("-", d));
                if digits.starts_with('.') {
                    *cell = format!("{sign}0{digits}");
                }
            }
        }
        if actual != oracle_rows {
            return Err(format!(
                "[ORACLE-MISMATCH] {}\n  pockettsql:  {actual:?}\n  sqlserver: {oracle_rows:?}",
                sc.name
            ));
        }
    }
    Ok(())
}

#[test]
fn differential_oracle_local_and_optional_sqlserver() {
    let ver_str = std::env::var("MSSQL_ORACLE_VERSION").unwrap_or_else(|_| "2022".to_string());
    let sql_ver = SqlServerVersion::parse_profile(&ver_str).expect("valid MSSQL_ORACLE_VERSION");
    let target_compat = compatibility(&sql_ver);
    let inst = Instance::in_memory().unwrap();
    inst.set_sql_version(sql_ver);
    let engine = Engine::new(inst);

    let oracle = oracle_credentials();
    let mode = if oracle.is_some() { "live SQL Server" } else { "local fixtures only" };
    let filter = std::env::var("ORACLE_FILTER").ok();

    let scenarios = oracle_scenarios(sql_ver);
    let mut skipped = 0usize;
    let mut selected = Vec::new();
    for (idx, sc) in scenarios.iter().enumerate() {
        if let Some(f) = &filter
            && !sc.name.contains(f.as_str())
        {
            continue;
        }
        if target_compat < min_compat(sc.name) || target_compat > max_compat(sc.name) {
            skipped += 1;
            continue;
        }
        selected.push((idx, sc));
    }
    // Each scenario owns its databases. Most live time is spent waiting on
    // sqlcmd, so a small pool shortens the run without sharing state.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((idx, sc)) = selected.get(at) else { break };
                    let result = check_scenario(&engine, *idx, sc, target_compat, oracle.as_ref());
                    match &result {
                        Ok(()) => println!("PASS {}", sc.name),
                        Err(detail) => println!("FAIL {detail}"),
                    }
                    results.lock().unwrap().push((*idx, result));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    assert_eq!(results.len(), selected.len(), "a scenario did not report a result");
    results.sort_by_key(|(idx, _)| *idx);
    let passed = results.iter().filter(|(_, r)| r.is_ok()).count();
    let failures: Vec<String> = results.into_iter().filter_map(|(_, r)| r.err()).collect();

    assert!(passed + failures.len() > 0, "No scenarios matched this filter and compatibility level");
    println!(
        "Oracle summary [{mode}] (SQL {ver_str}, compat {target_compat}): {passed} passed, {skipped} skipped, {} failed (total ran: {})",
        failures.len(),
        passed + failures.len()
    );
    assert!(
        failures.is_empty(),
        "Differential oracle failures ({}):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn top_level_compile_and_syntax_error_parity() {
    let ver_str = std::env::var("MSSQL_ORACLE_VERSION").unwrap_or_else(|_| "2022".to_string());
    let sql_ver = SqlServerVersion::parse_profile(&ver_str).expect("valid MSSQL_ORACLE_VERSION");
    let inst = Instance::in_memory().unwrap();
    inst.set_sql_version(sql_ver);
    let engine = Engine::new(inst);

    struct ErrCase {
        name: &'static str,
        setup: &'static str,
        bad_sql: &'static str,
        expected_num: i32,
        expected_sev: u8,
        expected_state: u8,
        expected_msg: &'static str,
    }

    let cases = vec![
        ErrCase {
            name: "cursor_static_is_read_only_16929",
            setup: "CREATE TABLE CurErr (id INT PRIMARY KEY); INSERT CurErr VALUES (1);",
            bad_sql: "DECLARE @i INT; DECLARE c CURSOR LOCAL STATIC FOR SELECT id FROM CurErr; OPEN c; FETCH NEXT FROM c INTO @i; UPDATE CurErr SET id = 1 WHERE CURRENT OF c;",
            expected_num: 16929,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "The cursor is READ ONLY.",
        },
        ErrCase {
            name: "cursor_position_without_a_row_16931",
            setup: "CREATE TABLE CurErr (id INT PRIMARY KEY); INSERT CurErr VALUES (1);",
            bad_sql: "DECLARE @i INT; DECLARE c CURSOR LOCAL FOR SELECT id FROM CurErr; OPEN c; DELETE CurErr WHERE CURRENT OF c;",
            expected_num: 16931,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "There are no rows in the current fetch buffer.",
        },
        ErrCase {
            name: "two_rowguid_columns_8196",
            setup: "",
            bad_sql: "CREATE TABLE G2 (a UNIQUEIDENTIFIER ROWGUIDCOL, b UNIQUEIDENTIFIER ROWGUIDCOL);",
            expected_num: 8196,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "Duplicate column specified as ROWGUIDCOL.",
        },
        ErrCase {
            name: "rowguid_of_another_type_2761",
            setup: "",
            bad_sql: "CREATE TABLE G2 (a INT ROWGUIDCOL);",
            expected_num: 2761,
            expected_sev: 16,
            expected_state: 2,
            expected_msg: "The ROWGUIDCOL property can only be specified on the uniqueidentifier data type.",
        },
        ErrCase {
            name: "no_identity_pseudocolumn_207",
            setup: "CREATE TABLE G3 (a INT);",
            bad_sql: "SELECT $IDENTITY FROM G3;",
            expected_num: 207,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "Invalid column name '$IDENTITY'.",
        },
        ErrCase {
            name: "role_with_members_15144",
            setup: "CREATE ROLE rr1; CREATE USER ru1 WITHOUT LOGIN; ALTER ROLE rr1 ADD MEMBER ru1;",
            bad_sql: "DROP ROLE rr1;",
            expected_num: 15144,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "The role has members. It must be empty before it can be dropped.",
        },
        ErrCase {
            name: "cursor_moves_forward_only_16911",
            setup: "CREATE TABLE CurErr (id INT PRIMARY KEY); INSERT CurErr VALUES (1);",
            bad_sql: "DECLARE @i INT; DECLARE c CURSOR LOCAL FOR SELECT id FROM CurErr; OPEN c; FETCH PRIOR FROM c INTO @i;",
            expected_num: 16911,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "fetch: The fetch type prior cannot be used with forward only cursors.",
        },
        ErrCase {
            name: "syntax_near_keyword_156",
            setup: "",
            bad_sql: "SELECT FROM",
            expected_num: 156,
            expected_sev: 15,
            expected_state: 1,
            expected_msg: "Incorrect syntax near the keyword 'FROM'.",
        },
        ErrCase {
            name: "syntax_near_token_102",
            setup: "",
            bad_sql: "SELECT 1 + )",
            expected_num: 102,
            expected_sev: 15,
            expected_state: 1,
            expected_msg: "Incorrect syntax near ')'.",
        },
        ErrCase {
            name: "undeclared_var_137",
            setup: "",
            bad_sql: "SELECT @missing_var;",
            expected_num: 137,
            expected_sev: 15,
            expected_state: 2,
            expected_msg: "Must declare the scalar variable \"@missing_var\".",
        },
        ErrCase {
            name: "unknown_builtin_fn_195",
            setup: "",
            bad_sql: "SELECT NO_SUCH_BUILTIN_FN(1);",
            expected_num: 195,
            expected_sev: 15,
            expected_state: 10,
            expected_msg: "'NO_SUCH_BUILTIN_FN' is not a recognized built-in function name.",
        },
        ErrCase {
            name: "invalid_column_207",
            setup: "CREATE TABLE ErrCols (Id INT);",
            bad_sql: "SELECT NoSuchCol FROM ErrCols;",
            expected_num: 207,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "Invalid column name 'NoSuchCol'.",
        },
        ErrCase {
            name: "invalid_object_208",
            setup: "",
            bad_sql: "SELECT * FROM dbo.NoSuchTbl208;",
            expected_num: 208,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "Invalid object name 'dbo.NoSuchTbl208'.",
        },
        ErrCase {
            name: "ambiguous_column_209",
            setup: "CREATE TABLE AmbA (Id INT); CREATE TABLE AmbB (Id INT);",
            bad_sql: "SELECT Id FROM AmbA CROSS JOIN AmbB;",
            expected_num: 209,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "Ambiguous column name 'Id'.",
        },
        ErrCase {
            name: "insert_mismatch_213",
            setup: "CREATE TABLE InsMis (A INT, B INT);",
            bad_sql: "INSERT INTO InsMis VALUES (1);",
            expected_num: 213,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "Column name or number of supplied values does not match table definition.",
        },
        ErrCase {
            name: "dup_column_2705",
            setup: "",
            bad_sql: "CREATE TABLE DupCol (A INT, A INT);",
            expected_num: 2705,
            expected_sev: 16,
            expected_state: 3,
            expected_msg: "Column names in each table must be unique. Column name 'A' in table 'DupCol' is specified more than once.",
        },
        ErrCase {
            name: "db_not_found_911",
            setup: "",
            bad_sql: "USE NoSuchDb_911;",
            expected_num: 911,
            expected_sev: 16,
            expected_state: 1,
            expected_msg: "Database 'NoSuchDb_911' does not exist. Make sure that the name is entered correctly.",
        },
    ];

    let oracle = oracle_credentials();
    let mode = if oracle.is_some() { "live SQL Server" } else { "local fixtures only" };
    let mut failures = Vec::new();

    let target_compat = compatibility(&sql_ver);
    for (idx, c) in cases.iter().enumerate() {
        let mut sess = engine.open_session("master", "sa").unwrap();
        let db = database_name("ErrTopDb", idx);
        sess.execute_batch(&format!("CREATE DATABASE {db}; GO ALTER DATABASE {db} SET COMPATIBILITY_LEVEL = {target_compat}; GO USE {db};"))
            .unwrap();
        if !c.setup.is_empty() {
            sess.execute_batch(c.setup).unwrap();
        }
        let err = match sess.execute_batch(c.bad_sql) {
            Ok(_) => {
                failures.push(format!("[{}] expected error, got Ok", c.name));
                continue;
            }
            Err(e) => e,
        };
        if (err.number, err.severity, err.state, err.message.as_str())
            != (c.expected_num, c.expected_sev, c.expected_state, c.expected_msg)
        {
            failures.push(format!(
                "[{}] local mismatch:\n  expected: ({}, {}, {}, {:?})\n  actual:   ({}, {}, {}, {:?})",
                c.name,
                c.expected_num,
                c.expected_sev,
                c.expected_state,
                c.expected_msg,
                err.number,
                err.severity,
                err.state,
                err.message
            ));
            continue;
        }

        if let Some((addr, pass)) = &oracle {
            let full_sql = format!(
                "CREATE DATABASE [{db}];\nGO\nALTER DATABASE [{db}] SET COMPATIBILITY_LEVEL = {target_compat};\nGO\nUSE [{db}];\nGO\n{}\nGO\n{}\nGO\nUSE master;\nIF DB_ID(N'{db}') IS NOT NULL BEGIN ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}]; END\nGO\n",
                c.setup, c.bad_sql
            );
            let sql_path = std::env::temp_dir().join(format!(
                "pockettsql_err_oracle_{}_{idx}.sql",
                std::process::id()
            ));
            std::fs::write(&sql_path, &full_sql).unwrap();
            let res = Command::new("sqlcmd")
                .args(["-S", addr, "-U", "sa", "-C", "-I", "-i", sql_path.to_str().unwrap()])
                .env("SQLCMDPASSWORD", pass)
                .stdin(Stdio::null())
                .output()
                .expect("sqlcmd failed");
            let _ = std::fs::remove_file(&sql_path);
            if !res.status.success() {
                failures.push(format!("[{}] sqlcmd exited with {}", c.name, res.status));
                continue;
            }
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&res.stdout),
                String::from_utf8_lossy(&res.stderr)
            );
            let lines: Vec<&str> = combined.lines().collect();
            let mut found = None;
            for (li, line) in lines.iter().enumerate() {
                if let Some(rest) = line.strip_prefix("Msg ")
                    && let Some((num_s, after_num)) = rest.split_once(", Level ")
                    && let Some((sev_s, after_sev)) = after_num.split_once(", State ")
                {
                    let state_s = after_sev.split(',').next().unwrap_or("").trim();
                    if let (Ok(num), Ok(sev), Ok(st)) = (
                        num_s.trim().parse::<i32>(),
                        sev_s.trim().parse::<u8>(),
                        state_s.parse::<u8>(),
                    ) {
                        let msg_line = lines.get(li + 1).map(|s| s.trim()).unwrap_or("");
                        found = Some((num, sev, st, msg_line.to_string()));
                        break;
                    }
                }
            }
            match found {
                Some((onum, osev, ost, omsg)) => {
                    if (err.number, err.severity, err.state, err.message.as_str())
                        != (onum, osev, ost, omsg.as_str())
                    {
                        failures.push(format!(
                            "[{}] SQL Server mismatch:\n  pockettsql:  ({}, {}, {}, {:?})\n  sqlserver: ({onum}, {osev}, {ost}, {:?})",
                            c.name, err.number, err.severity, err.state, err.message, omsg
                        ));
                    }
                }
                None => {
                    failures.push(format!(
                        "[{}] could not parse Msg from sqlcmd output:\n{combined}",
                        c.name
                    ));
                }
            }
        }
    }

    println!("Error summary [{mode}] (SQL {ver_str}, compat {target_compat}): {} cases, {} failed", cases.len(), failures.len());
    assert!(
        failures.is_empty(),
        "Top-level error parity failures ({}):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}
