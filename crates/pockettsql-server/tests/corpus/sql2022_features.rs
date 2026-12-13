use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "sql2022_is_distinct_from",
            setup: "CREATE TABLE DistTbl (Id INT PRIMARY KEY, A INT NULL, B NVARCHAR(20) NULL); INSERT INTO DistTbl VALUES (1, 10, N'hi'), (2, NULL, N'HI  '), (3, NULL, NULL);",
            query: "SELECT Id, CASE WHEN A IS DISTINCT FROM 10 THEN 1 ELSE 0 END AS D1, CASE WHEN A IS NOT DISTINCT FROM NULL THEN 1 ELSE 0 END AS D2, CASE WHEN B IS NOT DISTINCT FROM N'hi' THEN 1 ELSE 0 END AS D3 FROM DistTbl ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "0", "0", "1"],
                vec!["2", "1", "1", "1"],
                vec!["3", "1", "1", "0"],
            ],
        },
        Scenario {
            name: "sql2022_greatest_and_least",
            setup: "",
            query: "SELECT GREATEST(1, NULL, 9, 4) AS GInt, LEAST(5, NULL, 2, 8) AS LInt, GREATEST(NULL, NULL) AS GAllNull, GREATEST(N'apple', N'Zebra', NULL) AS GStr, LEAST(N'apple', N'Zebra') AS LStr;",
            expected_rows: vec![vec!["9", "2", "NULL", "Zebra", "apple"]],
        },
        Scenario {
            name: "sql2022_generate_series",
            setup: "",
            query: "SELECT value FROM GENERATE_SERIES(1, 7, 2) ORDER BY value; SELECT value FROM GENERATE_SERIES(5, 1, -2) ORDER BY value DESC; SELECT COUNT(*) FROM GENERATE_SERIES(10, 5, 1);",
            expected_rows: vec![
                vec!["1"],
                vec!["3"],
                vec!["5"],
                vec!["7"],
                vec!["5"],
                vec!["3"],
                vec!["1"],
                vec!["0"],
            ],
        },
        Scenario {
            name: "sql2022_date_bucket",
            setup: "",
            query: "SELECT CONVERT(VARCHAR(10), DATE_BUCKET(DAY, 7, CAST(N'2026-02-10' AS DATE), CAST(N'2026-02-01' AS DATE)), 120) AS DBDay, CONVERT(VARCHAR(19), DATE_BUCKET(HOUR, 4, CAST(N'2026-02-10 15:45:00' AS DATETIME2(0))), 120) AS DBHour;",
            expected_rows: vec![vec!["2026-02-08", "2026-02-10 12:00:00"]],
        },
        Scenario {
            name: "sql2022_json_object_array_path_exists",
            setup: "",
            query: r#"SELECT JSON_OBJECT(N'k': N'v', N'n': 42, N'missing': NULL ABSENT ON NULL) AS JObjAbs, JSON_OBJECT(N'a': 1, N'b': NULL NULL ON NULL) AS JObjNull, JSON_ARRAY(1, N'x', NULL, 2 ABSENT ON NULL) AS JArrAbs, JSON_ARRAY(1, NULL NULL ON NULL) AS JArrNull, JSON_PATH_EXISTS(N'{"a":{"b":1}}', N'$.a.b') AS P1, JSON_PATH_EXISTS(N'{"a":{"b":1}}', N'$.a.c') AS P0;"#,
            expected_rows: vec![vec![
                r#"{"k":"v","n":42}"#,
                r#"{"a":1,"b":null}"#,
                r#"[1,"x",2]"#,
                r#"[1,null]"#,
                "1",
                "0",
            ]],
        },
        Scenario {
            name: "sql2022_named_window_clause",
            setup: "CREATE TABLE WinNamed (Dept NVARCHAR(10), Id INT, Val INT); INSERT INTO WinNamed VALUES (N'A', 1, 10), (N'A', 2, 20), (N'B', 3, 5);",
            query: "SELECT Id, SUM(Val) OVER w AS DeptSum, ROW_NUMBER() OVER (w ORDER BY Id) AS Rn FROM WinNamed WINDOW w AS (PARTITION BY Dept) ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "30", "1"],
                vec!["2", "30", "2"],
                vec!["3", "5", "1"],
            ],
        },
    ]
}
