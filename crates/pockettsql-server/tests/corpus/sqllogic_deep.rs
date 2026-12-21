use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "deep_decimal_literal_precision",
            setup: "",
            query: "SELECT 1.00 / 3.00, 2.00 / 3.0000, CAST(0.6666666666 AS decimal(9,8))",
            expected_rows: vec![vec!["0.333333", "0.66666666", "0.66666667"]],
        },
        Scenario {
            name: "deep_decimal_division_scale",
            setup: "",
            query: "SELECT CAST(1 AS DECIMAL(6,2))/CAST(3 AS DECIMAL(6,2)), CAST(-2 AS DECIMAL(6,2))/CAST(3 AS DECIMAL(6,2)), CAST(2 AS DECIMAL(38,2))/CAST(3 AS DECIMAL(38,2)), CAST(-0.6666666666 AS decimal(10,9)), CAST(0.6666666666 AS decimal(7,6))",
            expected_rows: vec![vec!["0.333333333", "-0.666666666", "0.666666", "-0.666666667", "0.666667"]],
        },
        Scenario {
            name: "deep_three_valued_logic_nulls",
            setup: "",
            query: "SELECT CASE WHEN NULL = NULL THEN 1 ELSE 0 END,
                           CASE WHEN NULL IS NULL THEN 1 ELSE 0 END,
                           CASE WHEN (1 = 1 OR 1 = NULL) THEN 1 ELSE 0 END,
                           CASE WHEN (1 = 0 AND 1 = NULL) THEN 1 ELSE 0 END,
                           CASE WHEN NOT (1 = NULL) THEN 1 ELSE 0 END",
            expected_rows: vec![vec!["0", "1", "1", "0", "0"]],
        },
        Scenario {
            name: "deep_not_in_with_null_returns_empty",
            setup: "CREATE TABLE NumsA (V INT); INSERT INTO NumsA VALUES (1), (2), (3);
                    CREATE TABLE NumsB (V INT NULL); INSERT INTO NumsB VALUES (2), (NULL);",
            query: "SELECT COUNT(*) FROM NumsA WHERE V IN (SELECT V FROM NumsB);
                    SELECT COUNT(*) FROM NumsA WHERE V NOT IN (SELECT V FROM NumsB);",
            expected_rows: vec![vec!["1"], vec!["0"]],
        },
        Scenario {
            name: "deep_not_exists_with_nulls_ignores_nulls",
            setup: "CREATE TABLE ExLeft (Id INT); INSERT INTO ExLeft VALUES (1), (2), (3);
                    CREATE TABLE ExRight (Id INT NULL); INSERT INTO ExRight VALUES (2), (NULL);",
            query: "SELECT Id FROM ExLeft l WHERE NOT EXISTS (SELECT 1 FROM ExRight r WHERE r.Id = l.Id) ORDER BY Id;",
            expected_rows: vec![vec!["1"], vec!["3"]],
        },
        Scenario {
            name: "deep_all_any_quantifiers",
            setup: "CREATE TABLE QItems (Id INT PRIMARY KEY, Val INT NOT NULL);
                    INSERT INTO QItems VALUES (1, 10), (2, 20), (3, 30);",
            query: "SELECT COUNT(*) FROM QItems WHERE Val > ALL (SELECT Val FROM QItems WHERE Id < 3);
                    SELECT COUNT(*) FROM QItems WHERE Val > ANY (SELECT Val FROM QItems WHERE Id < 3);",
            expected_rows: vec![vec!["1"], vec!["2"]],
        },
        Scenario {
            name: "deep_multi_level_non_recursive_cte",
            setup: "CREATE TABLE SalesFact (Region NVARCHAR(10), Amt INT);
                    INSERT INTO SalesFact VALUES (N'N', 10), (N'N', 20), (N'S', 50);",
            query: "WITH ByReg AS (SELECT Region, SUM(Amt) AS Tot FROM SalesFact GROUP BY Region),
                         Ranked AS (SELECT Region, Tot, RANK() OVER (ORDER BY Tot DESC) AS Rk FROM ByReg)
                    SELECT Region, Tot, Rk FROM Ranked ORDER BY Rk;",
            expected_rows: vec![vec!["S", "50", "1"], vec!["N", "30", "2"]],
        },
        Scenario {
            name: "deep_window_moving_frame_rows_between",
            setup: "CREATE TABLE Series (Seq INT PRIMARY KEY, V INT);
                    INSERT INTO Series VALUES (1, 10), (2, 20), (3, 30), (4, 40);",
            query: "SELECT Seq,
                           SUM(V) OVER (ORDER BY Seq ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS MovingSum
                    FROM Series ORDER BY Seq;",
            expected_rows: vec![
                vec!["1", "30"],
                vec!["2", "60"],
                vec!["3", "90"],
                vec!["4", "70"],
            ],
        },
        Scenario {
            name: "deep_having_without_select_agg_in_proj",
            setup: "CREATE TABLE Depts (Dept NVARCHAR(10), Emp INT);
                    INSERT INTO Depts VALUES (N'A', 1), (N'A', 2), (N'B', 3);",
            query: "SELECT Dept FROM Depts GROUP BY Dept HAVING COUNT(*) > 1 ORDER BY Dept;",
            expected_rows: vec![vec!["A"]],
        },
        Scenario {
            name: "deep_coalesce_nullif_iif_choose",
            setup: "",
            query: "SELECT COALESCE(NULL, NULL, N'ok', N'later'),
                           COALESCE(CAST(NULLIF(5, 5) AS INT), -1),
                           NULLIF(5, 6),
                           IIF(10 > 20, N'big', N'small'),
                           CHOOSE(2, N'red', N'green', N'blue')",
            expected_rows: vec![vec!["ok", "-1", "5", "small", "green"]],
        },
        Scenario {
            name: "deep_division_rounding_and_modulo",
            setup: "",
            // SQL Edge returns decimal(14,6) for the literal divisor and
            // decimal(21,13) for the explicitly typed INT divisor.
            query: "SELECT 7 / 2, 7 % 2, -7 / 2, CAST(7 AS DECIMAL(10,2)) / 2, CAST(7 AS DECIMAL(10,2)) / CAST(2 AS INT)",
            expected_rows: vec![vec!["3", "1", "-3", "3.500000", "3.5000000000000"]],
        },
        Scenario {
            name: "deep_case_short_circuit_no_div_zero",
            setup: "CREATE TABLE Denoms (Id INT PRIMARY KEY, D INT);
                    INSERT INTO Denoms VALUES (1, 0), (2, 5);",
            query: "SELECT Id, CASE WHEN D = 0 THEN 0 ELSE 100 / D END FROM Denoms ORDER BY Id;",
            expected_rows: vec![vec!["1", "0"], vec!["2", "20"]],
        },
        Scenario {
            name: "deep_distinct_count_and_null_handling",
            setup: "CREATE TABLE AggNulls (Grp INT, Val INT NULL);
                    INSERT INTO AggNulls VALUES (1, 10), (1, 10), (1, NULL), (2, NULL);",
            query: "SELECT Grp, COUNT(*), COUNT(Val), COUNT(DISTINCT Val)
                    FROM AggNulls GROUP BY Grp ORDER BY Grp;",
            expected_rows: vec![vec!["1", "3", "2", "1"], vec!["2", "1", "0", "0"]],
        },
        Scenario {
            name: "deep_correlated_scalar_subquery",
            setup: "CREATE TABLE P (Id INT PRIMARY KEY); INSERT INTO P VALUES (1), (2), (3);
                    CREATE TABLE C (Pid INT, V INT); INSERT INTO C VALUES (1, 5), (1, 7), (3, 9);",
            query: "SELECT p.Id, COALESCE((SELECT SUM(c.V) FROM C c WHERE c.Pid = p.Id), 0) AS S
                    FROM P p ORDER BY p.Id;",
            expected_rows: vec![vec!["1", "12"], vec!["2", "0"], vec!["3", "9"]],
        },
        Scenario {
            name: "deep_cross_apply_and_outer_apply",
            setup: "CREATE TABLE Cats (Id INT PRIMARY KEY, Name NVARCHAR(20));
                    INSERT INTO Cats VALUES (1, N'Books'), (2, N'Empty');
                    CREATE TABLE Prods (CatId INT, Score INT);
                    INSERT INTO Prods VALUES (1, 10), (1, 30);",
            query: "SELECT c.Id, t.TopScore
                    FROM Cats c
                    OUTER APPLY (SELECT TOP 1 p.Score AS TopScore FROM Prods p WHERE p.CatId = c.Id ORDER BY p.Score DESC) t
                    ORDER BY c.Id;",
            expected_rows: vec![vec!["1", "30"], vec!["2", "NULL"]],
        },
        Scenario {
            name: "deep_intersect_and_except",
            setup: "",
            query: "SELECT n FROM (VALUES (1),(2),(3),(2)) a(n) INTERSECT SELECT n FROM (VALUES (2),(3),(4)) b(n) ORDER BY n;
                    SELECT n FROM (VALUES (1),(2),(3)) a(n) EXCEPT SELECT n FROM (VALUES (2),(4)) b(n) ORDER BY n;",
            expected_rows: vec![vec!["2"], vec!["3"], vec!["1"], vec!["3"]],
        },
        Scenario {
            name: "deep_rollup_grouping_sets",
            setup: "CREATE TABLE Rev (Yr INT, Q INT, Amt INT);
                    INSERT INTO Rev VALUES (2025, 1, 10), (2025, 2, 20), (2026, 1, 50);",
            query: "SELECT Yr, SUM(Amt) FROM Rev GROUP BY ROLLUP(Yr) ORDER BY COALESCE(Yr, 9999);",
            expected_rows: vec![vec!["2025", "30"], vec!["2026", "50"], vec!["NULL", "80"]],
        },
        Scenario {
            name: "deep_pivot_monthly_sales",
            setup: "CREATE TABLE MSales (Prod NVARCHAR(10), Qtr NVARCHAR(5), Amt INT);
                    INSERT INTO MSales VALUES (N'X', N'Q1', 10), (N'X', N'Q2', 20), (N'Y', N'Q1', 5);",
            query: "SELECT Prod, COALESCE(Q1, 0) AS Q1, COALESCE(Q2, 0) AS Q2
                    FROM (SELECT Prod, Qtr, Amt FROM MSales) src
                    PIVOT (SUM(Amt) FOR Qtr IN (Q1, Q2)) pvt
                    ORDER BY Prod;",
            expected_rows: vec![vec!["X", "10", "20"], vec!["Y", "5", "0"]],
        },
        Scenario {
            name: "deep_unpivot_quarters",
            setup: "CREATE TABLE QWide (Prod NVARCHAR(10), Q1 INT, Q2 INT);
                    INSERT INTO QWide VALUES (N'X', 10, 20);",
            query: "SELECT Prod, Qtr, Amt
                    FROM QWide
                    UNPIVOT (Amt FOR Qtr IN (Q1, Q2)) upvt
                    ORDER BY Qtr;",
            expected_rows: vec![vec!["X", "Q1", "10"], vec!["X", "Q2", "20"]],
        },
        Scenario {
            name: "deep_merge_join_and_filter",
            setup: "CREATE TABLE Inv (Id INT PRIMARY KEY, Qty INT);
                    INSERT INTO Inv VALUES (1, 10), (2, 5);",
            query: "MERGE INTO Inv AS t
                    USING (VALUES (1, 3), (3, 8)) AS s(Id, Delta)
                    ON t.Id = s.Id
                    WHEN MATCHED THEN UPDATE SET t.Qty = t.Qty + s.Delta
                    WHEN NOT MATCHED THEN INSERT (Id, Qty) VALUES (s.Id, s.Delta);
                    SELECT Id, Qty FROM Inv ORDER BY Id;",
            expected_rows: vec![vec!["1", "13"], vec!["2", "5"], vec!["3", "8"]],
        },
        Scenario {
            name: "deep_nested_try_catch_and_throw",
            setup: "",
            query: "BEGIN TRY
                        BEGIN TRY
                            SELECT 1 / 0;
                        END TRY
                        BEGIN CATCH
                            THROW 50001, N'Rethrown inner error', 1;
                        END CATCH;
                    END TRY
                    BEGIN CATCH
                        SELECT ERROR_NUMBER(), ERROR_MESSAGE();
                    END CATCH;",
            expected_rows: vec![vec!["50001", "Rethrown inner error"]],
        },
        Scenario {
            name: "deep_save_tran_partial_rollback",
            setup: "CREATE TABLE SaveTbl (Id INT PRIMARY KEY);",
            query: "BEGIN TRAN;
                    INSERT INTO SaveTbl VALUES (1);
                    SAVE TRAN sp1;
                    INSERT INTO SaveTbl VALUES (2);
                    ROLLBACK TRAN sp1;
                    COMMIT TRAN;
                    SELECT Id FROM SaveTbl ORDER BY Id;",
            expected_rows: vec![vec!["1"]],
        },
        Scenario {
            name: "deep_top_with_ties_percent",
            setup: "CREATE TABLE Scores (Id INT PRIMARY KEY, Pts INT);
                    INSERT INTO Scores VALUES (1, 100), (2, 100), (3, 90), (4, 80);",
            query: "SELECT COUNT(*) FROM (SELECT TOP 1 WITH TIES Id FROM Scores ORDER BY Pts DESC) t;
                    SELECT COUNT(*) FROM (SELECT TOP 50 PERCENT Id FROM Scores ORDER BY Id) sub;",
            expected_rows: vec![vec!["2"], vec!["2"]],
        },
        Scenario {
            name: "deep_string_functions_stuff_patindex_replicate",
            setup: "",
            query: "SELECT STUFF(N'abcdef', 2, 3, N'XYZ'),
                           PATINDEX(N'%[0-9]%', N'abc45def'),
                           REPLICATE(N'ab', 3),
                           REVERSE(N'SQL')",
            expected_rows: vec![vec!["aXYZef", "4", "ababab", "LQS"]],
        },
        Scenario {
            name: "deep_bit_and_math_functions",
            setup: "",
            query: "SELECT SIGN(-42), ABS(-7), CEILING(2.1), FLOOR(2.9), ROUND(12.345, 2)",
            expected_rows: vec![vec!["-1", "7", "3", "2", "12.350"]],
        },
        Scenario {
            name: "deep_first_last_ntile_percent_rank",
            setup: "CREATE TABLE Grades (Id INT PRIMARY KEY, Val INT);
                    INSERT INTO Grades VALUES (1, 10), (2, 20), (3, 30), (4, 40);",
            query: "SELECT Id,
                           FIRST_VALUE(Val) OVER (ORDER BY Id) AS F,
                           NTILE(2) OVER (ORDER BY Id) AS Tile
                    FROM Grades ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "10", "1"],
                vec!["2", "10", "1"],
                vec!["3", "10", "2"],
                vec!["4", "10", "2"],
            ],
        },
        Scenario {
            name: "deep_derived_table_and_values_ctor",
            setup: "",
            query: "SELECT v.Id, v.Label
                    FROM (VALUES (1, N'A'), (2, N'B')) AS v(Id, Label)
                    WHERE v.Id = 2;",
            expected_rows: vec![vec!["2", "B"]],
        },
        Scenario {
            name: "deep_update_from_join_alias",
            setup: "CREATE TABLE TargetUpd (Id INT PRIMARY KEY, V INT);
                    INSERT INTO TargetUpd VALUES (1, 10), (2, 20);
                    CREATE TABLE DeltaUpd (Id INT PRIMARY KEY, AddV INT);
                    INSERT INTO DeltaUpd VALUES (1, 5), (2, 15);",
            query: "UPDATE t SET t.V = t.V + d.AddV
                    FROM TargetUpd t
                    JOIN DeltaUpd d ON d.Id = t.Id;
                    SELECT Id, V FROM TargetUpd ORDER BY Id;",
            expected_rows: vec![vec!["1", "15"], vec!["2", "35"]],
        },
    ]
}
