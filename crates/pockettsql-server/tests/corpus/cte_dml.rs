use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "cte_chained_with_column_aliases",
            setup: "",
            query: "WITH a(x) AS (SELECT 10 UNION ALL SELECT 20), b(x, y) AS (SELECT x, x * 2 FROM a) SELECT x, y FROM b ORDER BY x;",
            expected_rows: vec![vec!["10", "20"], vec!["20", "40"]],
        },
        Scenario {
            name: "cte_recursive_maxrecursion",
            setup: "",
            query: "WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT n FROM r ORDER BY n OPTION (MAXRECURSION 10); BEGIN TRY WITH inf AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM inf) SELECT COUNT(*) FROM inf OPTION (MAXRECURSION 5); END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS Err; END CATCH;",
            expected_rows: vec![
                vec!["1"],
                vec!["2"],
                vec!["3"],
                vec!["4"],
                vec!["5"],
                vec!["530"],
            ],
        },
        Scenario {
            name: "dml_update_from_join_and_delete_from_join",
            setup: "CREATE TABLE Inv (Id INT PRIMARY KEY, Qty INT); CREATE TABLE Adj (Id INT PRIMARY KEY, Delta INT, RemoveFlag BIT); INSERT INTO Inv VALUES (1, 10), (2, 20), (3, 30); INSERT INTO Adj VALUES (1, 5, 0), (2, 0, 1);",
            query: "UPDATE i SET i.Qty = i.Qty + a.Delta FROM Inv i JOIN Adj a ON i.Id = a.Id WHERE a.RemoveFlag = 0; DELETE i FROM Inv i JOIN Adj a ON i.Id = a.Id WHERE a.RemoveFlag = 1; SELECT Id, Qty FROM Inv ORDER BY Id;",
            expected_rows: vec![vec!["1", "15"], vec!["3", "30"]],
        },
        Scenario {
            name: "dml_insert_select_and_select_into_temp",
            setup: "CREATE TABLE SrcT (Id INT, Name NVARCHAR(10)); CREATE TABLE DstT (Id INT, Name NVARCHAR(10)); INSERT INTO SrcT VALUES (1, N'A'), (2, N'B');",
            query: "INSERT INTO DstT (Id, Name) SELECT Id, Name FROM SrcT WHERE Id > 1; SELECT Id, Name INTO #TmpS FROM SrcT; SELECT Id, Name FROM DstT; SELECT COUNT(*) FROM #TmpS;",
            expected_rows: vec![vec!["2", "B"], vec!["2"]],
        },
        Scenario {
            name: "dml_insert_exec_proc",
            setup: "CREATE PROCEDURE dbo.GetSeqRows @MinV INT AS BEGIN SELECT @MinV AS V UNION ALL SELECT @MinV + 10; END;",
            query: "CREATE TABLE #Dest (V INT); INSERT INTO #Dest EXEC dbo.GetSeqRows @MinV = 5; SELECT V FROM #Dest ORDER BY V;",
            expected_rows: vec![vec!["5"], vec!["15"]],
        },
        Scenario {
            name: "dml_output_inserted_deleted_into",
            setup: "CREATE TABLE ItemsO (Id INT PRIMARY KEY, V INT); INSERT INTO ItemsO VALUES (1, 10);",
            query: "DECLARE @Log TABLE (OldV INT, NewV INT); INSERT INTO ItemsO (Id, V) OUTPUT INSERTED.Id, INSERTED.V VALUES (2, 20); UPDATE ItemsO SET V = V + 5 OUTPUT DELETED.V, INSERTED.V INTO @Log WHERE Id = 1; SELECT OldV, NewV FROM @Log;",
            expected_rows: vec![vec!["2", "20"], vec!["10", "15"]],
        },
        Scenario {
            name: "dml_merge_extra_and_predicates",
            setup: "CREATE TABLE MT (Id INT PRIMARY KEY, V INT); INSERT INTO MT VALUES (1, 10), (2, 20);",
            query: "MERGE INTO MT AS t USING (VALUES (1, 0), (2, 99), (3, -1), (4, 40)) AS s(Id, V) ON t.Id = s.Id WHEN MATCHED AND s.V = 0 THEN DELETE WHEN MATCHED THEN UPDATE SET t.V = s.V WHEN NOT MATCHED AND s.V > 0 THEN INSERT (Id, V) VALUES (s.Id, s.V); SELECT Id, V FROM MT ORDER BY Id;",
            expected_rows: vec![vec!["2", "99"], vec!["4", "40"]],
        },
    ]
}
