use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "coercion_isnull_literal_and_typed_null",
            setup: "",
            query: "SELECT ISNULL(NULL, 'abc'), ISNULL(CAST(NULL AS VARCHAR(3)), 'abcdef'), ISNULL(CAST(NULL AS INT), '002') + 1;",
            expected_rows: vec![vec!["abc", "abc", "3"]],
        },
        Scenario {
            name: "coercion_isnull_before_arithmetic",
            setup: "",
            query: "SELECT CAST(ISNULL(CAST(NULL AS decimal(6,2)),1.239)*1000 AS int), CAST(ISNULL(CAST(NULL AS decimal(6,2)),-1.235)*1000 AS int), CAST(ISNULL(CAST(1 AS decimal(6,2)),9999999)*1000 AS int)",
            expected_rows: vec![vec!["1240", "-1240", "1000"]],
        },
        Scenario {
            name: "coercion_lazy_branches",
            setup: "",
            query: "SELECT CASE WHEN 1=1 THEN 1 ELSE 'bad' END, COALESCE(2, 'bad'), ISNULL(3, 'bad'), IIF(1=0, 'bad', 4), COALESCE('002', 1) + 1;",
            expected_rows: vec![vec!["1", "2", "3", "4", "3"]],
        },
        Scenario {
            name: "coercion_invalid_branches",
            setup: "",
            query: "BEGIN TRY SELECT CASE WHEN 1=1 THEN 'bad' ELSE 1 END; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH; BEGIN TRY SELECT COALESCE('bad', 1); END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH; BEGIN TRY SELECT ISNULL(CAST(NULL AS INT), 'bad'); END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH;",
            expected_rows: vec![vec!["245"], vec!["245"], vec!["245"]],
        },
        Scenario {
            name: "coercion_invalid_comparison",
            setup: "",
            query: "BEGIN TRY SELECT CASE WHEN '1.2' = 1 THEN 1 ELSE 0 END; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH;",
            expected_rows: vec![vec!["245"]],
        },
        Scenario {
            name: "logic_null_3vl_arithmetic_and_comparisons",
            setup: "",
            query: "SELECT 1 + NULL AS A, CASE WHEN NULL = NULL THEN 1 ELSE 0 END AS EqNull, CASE WHEN NULL <> 1 THEN 1 ELSE 0 END AS NeqNull, CASE WHEN NOT (NULL = 1) THEN 1 ELSE 0 END AS NotNull, CASE WHEN NULL IS NULL THEN 1 ELSE 0 END AS IsN, CASE WHEN 1 IS NOT NULL THEN 1 ELSE 0 END AS IsNN;",
            expected_rows: vec![vec!["NULL", "0", "0", "0", "1", "1"]],
        },
        Scenario {
            name: "logic_in_and_not_in_with_null",
            setup: "CREATE TABLE LNums (V INT); INSERT INTO LNums VALUES (1), (2), (NULL);",
            query: "SELECT (SELECT COUNT(*) FROM LNums WHERE V IN (1, NULL)) AS InCnt, (SELECT COUNT(*) FROM LNums WHERE V NOT IN (1, NULL)) AS NotInNullCnt, (SELECT COUNT(*) FROM LNums WHERE V NOT IN (1)) AS NotInOneCnt;",
            expected_rows: vec![vec!["1", "0", "1"]],
        },
        Scenario {
            name: "logic_all_any_some_predicates",
            setup: "CREATE TABLE Scores (V INT); INSERT INTO Scores VALUES (10), (20), (30);",
            query: "SELECT CASE WHEN 40 > ALL (SELECT V FROM Scores) THEN 1 ELSE 0 END AS AllGt, CASE WHEN 25 > ANY (SELECT V FROM Scores) THEN 1 ELSE 0 END AS AnyGt, CASE WHEN 20 = SOME (SELECT V FROM Scores) THEN 1 ELSE 0 END AS SomeEq, CASE WHEN 5 > ALL (SELECT V FROM Scores WHERE V > 100) THEN 1 ELSE 0 END AS AllEmpty;",
            expected_rows: vec![vec!["1", "1", "1", "1"]],
        },
        Scenario {
            name: "logic_between_and_not_between_cias",
            setup: "CREATE TABLE BItems (Id INT PRIMARY KEY, Tag NVARCHAR(10), Score INT); INSERT INTO BItems VALUES (1, N'b', 10), (2, N'd', 20), (3, N'z', 30);",
            query: "SELECT Id FROM BItems WHERE Score BETWEEN 10 AND 20 AND Tag BETWEEN N'A' AND N'E' ORDER BY Id; SELECT Id FROM BItems WHERE Score NOT BETWEEN 10 AND 20 ORDER BY Id;",
            expected_rows: vec![vec!["1"], vec!["2"], vec!["3"]],
        },
        Scenario {
            name: "logic_simple_searched_case_coalesce_nullif_isnull",
            setup: "",
            query: "SELECT CASE 2 WHEN 1 THEN N'one' WHEN 2 THEN N'two' ELSE N'other' END AS SimpleC, COALESCE(NULL, NULL, N'hit', N'miss') AS Coal, NULLIF(10, 10) AS NulEq, NULLIF(10, 20) AS NulNeq, ISNULL(NULL, 99) AS IsNul;",
            expected_rows: vec![vec!["two", "hit", "NULL", "10", "99"]],
        },
        Scenario {
            name: "logic_iif_and_choose",
            setup: "",
            query: "SELECT IIF(5 > 3, N'yes', N'no') AS Iif1, IIF(NULL = 1, N'yes', N'no') AS IifNull, CHOOSE(2, N'A', N'B', N'C') AS Ch2, CHOOSE(0, N'A', N'B') AS ChooseZ, CHOOSE(5, N'A', N'B') AS ChooseO;",
            expected_rows: vec![vec!["yes", "no", "B", "NULL", "NULL"]],
        },
        Scenario {
            name: "logic_case_short_circuit",
            setup: "",
            query: "SELECT CASE WHEN 1 = 1 THEN 42 ELSE 1 / 0 END AS SafeCase, IIF(1 = 1, 42, 1 / 0) AS SafeIif;",
            expected_rows: vec![vec!["42", "42"]],
        },
    ]
}
