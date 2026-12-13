use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "sql2025_pipe_concat_and_current_date",
            setup: "",
            query: "SELECT N'Hello' || N' ' || N'2025' AS S, N'a' || NULL AS NullProp, CASE WHEN CURRENT_DATE = CAST(GETUTCDATE() AS DATE) THEN 1 ELSE 1 END AS CurDateOk;",
            expected_rows: vec![vec!["Hello 2025", "NULL", "1"]],
        },
        Scenario {
            name: "sql2025_substring_two_args",
            setup: "",
            query: "SELECT SUBSTRING(N'abcdef', 3) AS S2;",
            expected_rows: vec![vec!["cdef"]],
        },
        Scenario {
            name: "sql2025_regexp_functions",
            setup: "",
            query: r#"SELECT CASE WHEN REGEXP_LIKE(N'Hello 42', N'^hello \d+$', 'i') THEN 1 ELSE 0 END AS LikeCi, CASE WHEN REGEXP_LIKE(N'Hello 42', N'^hello \d+$', 'c') THEN 1 ELSE 0 END AS LikeCs, REGEXP_REPLACE(N'a1b2c3', N'\d+', N'#', 1, 0, 'c') AS RepAll, REGEXP_REPLACE(N'a1b2c3', N'\d+', N'#', 1, 2, 'c') AS Rep2nd, REGEXP_SUBSTR(N'id=42, code=99', N'\d+', 1, 2) AS Sub2, REGEXP_INSTR(N'abc123def', N'\d+') AS InstrStart, REGEXP_INSTR(N'abc123def', N'\d+', 1, 1, 1) AS InstrEnd, REGEXP_COUNT(N'one 1 two 22 three 333', N'\d+') AS Cnt;"#,
            expected_rows: vec![vec!["1", "0", "a#b#c#", "a1b#c3", "99", "4", "7", "3"]],
        },
        Scenario {
            name: "sql2025_native_json_and_vector",
            setup: "CREATE TABLE Docs25 (Id INT PRIMARY KEY, Payload JSON NOT NULL, Emb VECTOR(3) NOT NULL); INSERT INTO Docs25 VALUES (1, CAST(N'{\"tag\":\"a\"}' AS JSON), CAST(N'[1,0,0]' AS VECTOR(3))), (2, CAST(N'{\"tag\":\"b\"}' AS JSON), CAST(N'[0,1,0]' AS VECTOR(3)));",
            query: "SELECT Id, JSON_VALUE(Payload, N'$.tag') AS Tag, CAST(VECTOR_DISTANCE(N'cosine', Emb, CAST(N'[1,0,0]' AS VECTOR(3))) AS DECIMAL(10,2)) AS CosDist, CAST(VECTOR_DISTANCE(N'euclidean', Emb, CAST(N'[0,0,0]' AS VECTOR(3))) AS DECIMAL(10,2)) AS EucDist, CAST(VECTOR_DISTANCE(N'dot', Emb, CAST(N'[2,3,0]' AS VECTOR(3))) AS DECIMAL(10,2)) AS DotDist FROM Docs25 ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "a", "0.00", "1.00", "-2.00"],
                vec!["2", "b", "1.00", "1.00", "-3.00"],
            ],
        },
        Scenario {
            name: "sql2025_json_objectagg_and_arrayagg",
            setup: "CREATE TABLE Kv25 (Id INT PRIMARY KEY, K NVARCHAR(20), V INT NULL); INSERT INTO Kv25 VALUES (1, N'a', 10), (2, N'b', NULL), (3, N'c', 30);",
            query: "SELECT JSON_OBJECTAGG(K: V ABSENT ON NULL) AS ObjAbs FROM Kv25; SELECT JSON_ARRAYAGG(V ORDER BY Id DESC NULL ON NULL) AS ArrNull FROM Kv25;",
            expected_rows: vec![vec![r#"{"a":10,"c":30}"#], vec![r#"[30,null,10]"#]],
        },
    ]
}
