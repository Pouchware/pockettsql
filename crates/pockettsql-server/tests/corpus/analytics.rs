use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "analytics_rank_distinct_before_ties",
            setup: "CREATE TABLE RankPlants(plant INT, line INT);
                    INSERT RankPlants VALUES (1,2),(1,2),(1,NULL),(2,3);",
            query: "SELECT plant,line FROM (
                        SELECT DISTINCT TOP (3) WITH TIES plant,line FROM RankPlants ORDER BY plant
                    ) ranked ORDER BY plant,line;",
            expected_rows: vec![vec!["1","NULL"],vec!["1","2"],vec!["2","3"]],
        },
        Scenario {
            name: "analytics_grouping_masks_nullable_keys",
            setup: "CREATE TABLE ProductionMasks(plant INT NOT NULL, line INT, qty INT);
                    INSERT ProductionMasks VALUES (1,2,10),(1,2,20),(1,NULL,5),(2,3,7);",
            query: "SELECT plant, line, GROUPING_ID(plant,line) AS mask, GROUPING_ID(line,plant) AS rev,
                           COUNT(line) AS present, SUM(plant) AS plants, SUM(qty) AS units
                    FROM ProductionMasks GROUP BY CUBE(plant,line)
                    HAVING GROUPING(line)=1 OR GROUPING(plant)=1
                    ORDER BY mask,plant,line;",
            expected_rows: vec![
                vec!["1", "NULL", "1", "2", "2", "3", "35"],
                vec!["2", "NULL", "1", "2", "1", "2", "7"],
                vec!["NULL", "NULL", "2", "1", "0", "1", "5"],
                vec!["NULL", "2", "2", "1", "2", "2", "30"],
                vec!["NULL", "3", "2", "1", "1", "2", "7"],
                vec!["NULL", "NULL", "3", "3", "3", "5", "42"],
            ],
        },
        // The first shift loses 5 + 60 + 5 minutes. The nested interval
        // must not hide the earlier interval's end when clipping event 4.
        Scenario {
            name: "manufacturing_shift_oee",
            setup: include_str!("workloads/oee_setup.sql"),
            query: include_str!("workloads/oee.sql"),
            expected_rows: vec![
                vec!["1", "28800", "4200", "24600", "0.854167", "0.900000", "0.951220", "0.731250"],
                vec!["2", "28800", "1200", "27600", "0.958333", "0.000000", "NULL", "0.000000"],
                vec!["3", "900", "0", "900", "1.000000", "1.000000", "1.000000", "1.000000"],
            ],
        },
        Scenario {
            name: "analytics_aggregates_null_and_integer_avg",
            setup: "CREATE TABLE ANums (Grp INT, V INT NULL); INSERT INTO ANums VALUES (1, 1), (1, 2), (1, NULL), (2, 10), (2, 10);",
            query: "SELECT Grp, COUNT(*) AS CntAll, COUNT(V) AS CntVal, COUNT(DISTINCT V) AS CntDist, SUM(V) AS SumV, AVG(V) AS IntAvg, AVG(CAST(V AS DECIMAL(10,2))) AS DecAvg, MIN(V) AS MinV, MAX(V) AS MaxV FROM ANums GROUP BY Grp HAVING COUNT(*) >= 2 ORDER BY Grp;",
            expected_rows: vec![
                vec!["1", "3", "2", "2", "3", "1", "1.500000", "1", "2"],
                vec!["2", "2", "2", "1", "20", "10", "10.000000", "10", "10"],
            ],
        },
        Scenario {
            name: "analytics_cube_and_grouping_sets",
            setup: "CREATE TABLE SalesG (Reg NVARCHAR(10), Cat NVARCHAR(10), Amt INT); INSERT INTO SalesG VALUES (N'EU', N'Book', 10), (N'EU', N'Pen', 5), (N'US', N'Book', 20);",
            query: "SELECT Reg, Cat, SUM(Amt) AS Tot, GROUPING(Reg) AS Gr, GROUPING(Cat) AS Gc FROM SalesG GROUP BY CUBE(Reg, Cat) ORDER BY Gr, Gc, Reg, Cat;",
            expected_rows: vec![
                vec!["EU", "Book", "10", "0", "0"],
                vec!["EU", "Pen", "5", "0", "0"],
                vec!["US", "Book", "20", "0", "0"],
                vec!["EU", "NULL", "15", "0", "1"],
                vec!["US", "NULL", "20", "0", "1"],
                vec!["NULL", "Book", "30", "1", "0"],
                vec!["NULL", "Pen", "5", "1", "0"],
                vec!["NULL", "NULL", "35", "1", "1"],
            ],
        },
        Scenario {
            name: "analytics_grouping_sets_explicit",
            setup: "CREATE TABLE SalesGs (A NVARCHAR(10), B NVARCHAR(10), V INT); INSERT INTO SalesGs VALUES (N'x', N'p', 4), (N'y', N'q', 6);",
            query: "SELECT A, B, SUM(V) AS Tot FROM SalesGs GROUP BY GROUPING SETS ((A), (B), ()) ORDER BY COALESCE(A, N'zz'), COALESCE(B, N'zz');",
            expected_rows: vec![
                vec!["x", "NULL", "4"],
                vec!["y", "NULL", "6"],
                vec!["NULL", "p", "4"],
                vec!["NULL", "q", "6"],
                vec!["NULL", "NULL", "10"],
            ],
        },
        Scenario {
            name: "analytics_unpivot_columns_to_rows",
            setup: "CREATE TABLE QtrWide (Id INT PRIMARY KEY, Q1 INT NULL, Q2 INT NULL, Q3 INT NULL); INSERT INTO QtrWide VALUES (1, 10, NULL, 30), (2, 5, 15, 25);",
            query: "SELECT Id, Qtr, Amt FROM QtrWide UNPIVOT (Amt FOR Qtr IN (Q1, Q2, Q3)) u ORDER BY Id, Qtr;",
            expected_rows: vec![
                vec!["1", "Q1", "10"],
                vec!["1", "Q3", "30"],
                vec!["2", "Q1", "5"],
                vec!["2", "Q2", "15"],
                vec!["2", "Q3", "25"],
            ],
        },
        Scenario {
            name: "analytics_ranking_ties_and_ntile",
            setup: "CREATE TABLE Rk (Id INT PRIMARY KEY, Sc INT); INSERT INTO Rk VALUES (1, 100), (2, 100), (3, 90), (4, 80);",
            query: "SELECT Id, ROW_NUMBER() OVER (ORDER BY Sc DESC, Id) AS Rn, RANK() OVER (ORDER BY Sc DESC) AS Rnk, DENSE_RANK() OVER (ORDER BY Sc DESC) AS Drnk, NTILE(2) OVER (ORDER BY Id) AS Nt FROM Rk ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "1", "1", "1", "1"],
                vec!["2", "2", "1", "1", "1"],
                vec!["3", "3", "3", "2", "2"],
                vec!["4", "4", "4", "3", "2"],
            ],
        },
        Scenario {
            name: "analytics_percent_rank_cume_dist_first_last",
            setup: "CREATE TABLE WinVals (Id INT PRIMARY KEY, V INT); INSERT INTO WinVals VALUES (1, 10), (2, 20), (3, 30);",
            query: "SELECT Id, CAST(PERCENT_RANK() OVER (ORDER BY V) AS DECIMAL(10,2)) AS Pr, CAST(CUME_DIST() OVER (ORDER BY V) AS DECIMAL(10,2)) AS Cd, FIRST_VALUE(V) OVER (ORDER BY Id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS Fv, LAST_VALUE(V) OVER (ORDER BY Id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS Lv FROM WinVals ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "0.00", "0.33", "10", "30"],
                vec!["2", "0.50", "0.67", "10", "30"],
                vec!["3", "1.00", "1.00", "10", "30"],
            ],
        },
        Scenario {
            name: "analytics_lag_lead_partition_offset",
            setup: "CREATE TABLE LData (G INT, Id INT, V INT); INSERT INTO LData VALUES (1, 1, 10), (1, 2, 20), (1, 3, 30), (2, 4, 40);",
            query: "SELECT Id, LAG(V, 2, -1) OVER (PARTITION BY G ORDER BY Id) AS Lag2, LEAD(V, 1, 999) OVER (PARTITION BY G ORDER BY Id) AS Lead1 FROM LData ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "-1", "20"],
                vec!["2", "-1", "30"],
                vec!["3", "10", "999"],
                vec!["4", "-1", "999"],
            ],
        },
        Scenario {
            name: "analytics_top_with_ties_and_top_percent",
            setup: "CREATE TABLE TopT (Id INT PRIMARY KEY, Sc INT); INSERT INTO TopT VALUES (1, 50), (2, 50), (3, 50), (4, 10);",
            query: "SELECT TOP 1 WITH TIES Id FROM TopT ORDER BY Sc DESC; SELECT TOP 50 PERCENT Id FROM TopT ORDER BY Id;",
            expected_rows: vec![
                vec!["1"],
                vec!["2"],
                vec!["3"],
                vec!["1"],
                vec!["2"],
            ],
        },
        Scenario {
            name: "pivot_aggregates_have_their_own_types",
            setup: "CREATE TABLE PvT (R NVARCHAR(5), M CHAR(2), D DECIMAL(9, 2), S SMALLINT, V VARCHAR(5)); INSERT PvT VALUES (N'a', 'm1', 1.25, 3, 'x'), (N'a', 'm1', 2, 4, 'y'), (N'b', 'm2', 5, 30000, 'z'), (N'b', 'm2', 5, 30000, NULL);",
            query: "SELECT * FROM (SELECT R, M, D FROM PvT) s PIVOT (AVG(D) FOR M IN ([m1], [m2])) p ORDER BY R; SELECT * FROM (SELECT R, M, S FROM PvT) s PIVOT (SUM(S) FOR M IN ([m1], [m2])) p ORDER BY R;
                    SELECT * FROM (SELECT R, M, V FROM PvT) s PIVOT (COUNT_BIG(V) FOR M IN ([m1], [m2])) p ORDER BY R; SELECT * FROM (SELECT R, M, S FROM PvT) s PIVOT (VARP(S) FOR M IN ([m1], [m2])) p ORDER BY R;
                    SELECT SQL_VARIANT_PROPERTY(m1, 'BaseType'), SQL_VARIANT_PROPERTY(m1, 'Precision'), SQL_VARIANT_PROPERTY(m1, 'Scale') FROM (SELECT M, D FROM PvT) s PIVOT (SUM(D) FOR M IN ([m1], [m2])) p;",
            expected_rows: vec![
                vec!["a", "1.625000", "NULL"],
                vec!["b", "NULL", "5.000000"],
                vec!["a", "7", "NULL"],
                vec!["b", "NULL", "60000"],
                vec!["a", "2", "0"],
                vec!["b", "0", "1"],
                vec!["a", "0.25", "NULL"],
                vec!["b", "NULL", "0"],
                vec!["decimal", "38", "2"],
            ],
        },
        Scenario {
            name: "split_and_translate_keep_the_string_type",
            setup: "",
            query: "SELECT value, SQL_VARIANT_PROPERTY(value, 'BaseType'), SQL_VARIANT_PROPERTY(value, 'MaxLength') FROM STRING_SPLIT('a,bc', ','); SELECT SQL_VARIANT_PROPERTY(value, 'BaseType'), SQL_VARIANT_PROPERTY(value, 'MaxLength') FROM STRING_SPLIT('a,bc', N',');
                    DECLARE @c CHAR(6) = 'a,b'; SELECT '[' + value + ']', DATALENGTH(value) FROM STRING_SPLIT(@c, ','); SELECT SQL_VARIANT_PROPERTY(TRANSLATE('abc', 'a', 'b'), 'BaseType'), SQL_VARIANT_PROPERTY(TRANSLATE('abc', 'a', 'b'), 'MaxLength'), SQL_VARIANT_PROPERTY(TRANSLATE('abc', N'a', 'b'), 'BaseType');",
            expected_rows: vec![
                vec!["a", "varchar", "4"],
                vec!["bc", "varchar", "4"],
                vec!["nvarchar", "8"],
                vec!["nvarchar", "8"],
                vec!["[a]", "1"],
                vec!["[b   ]", "4"],
                vec!["varchar", "8000", "nvarchar"],
            ],
        },
        Scenario {
            name: "ungrouped_columns_are_refused",
            setup: "CREATE TABLE GrpT (Id INT PRIMARY KEY, A INT, B INT, S VARCHAR(5)); INSERT GrpT VALUES (1, 1, 10, 'x'), (2, 1, 20, 'y'), (3, 2, 30, 'x');",
            query: "DECLARE @q TABLE (Id INT IDENTITY, Q NVARCHAR(400)); INSERT @q (Q) VALUES (N'SELECT A, COUNT(*) FROM GrpT'), (N'SELECT A FROM GrpT GROUP BY A HAVING B > 1'), (N'SELECT A FROM GrpT GROUP BY A ORDER BY B'), (N'SELECT 1 + A FROM GrpT GROUP BY A + 1'),
                    (N'SELECT g.A, SUM(h.B) FROM GrpT g JOIN GrpT h ON h.Id = g.Id GROUP BY h.A'), (N'SELECT A, (SELECT MAX(h.S) FROM GrpT h WHERE h.B = g.B) FROM GrpT g GROUP BY A'), (N'SELECT DISTINCT A FROM GrpT ORDER BY Id'), (N'SELECT A FROM GrpT ORDER BY 2'), (N'SELECT A FROM GrpT ORDER BY A, A'),
                    (N'SELECT A, B AS A FROM GrpT ORDER BY A'), (N'SELECT A AS k FROM GrpT ORDER BY k + 1'), (N'SELECT A FROM GrpT ORDER BY NULL'), (N'SELECT A FROM GrpT WHERE A'), (N'IF 1 SELECT 1'), (N'SELECT ROW_NUMBER() OVER (PARTITION BY A) FROM GrpT'), (N'SELECT ROW_NUMBER() OVER (ORDER BY 1) FROM GrpT'),
                    (N'SELECT CASE WHEN A = 1 THEN NULL END FROM GrpT'), (N'SELECT COALESCE(NULL, NULL)'), (N'SELECT NULLIF(NULL, 1)'), (N'SELECT A FROM GrpT UNION SELECT B FROM GrpT ORDER BY A + 1'), (N'SELECT A FROM GrpT GROUP BY 1');
                    DECLARE @i INT = 1, @s NVARCHAR(400); DECLARE @r TABLE (Id INT, N INT, V INT, T INT);
                    WHILE @i <= (SELECT MAX(Id) FROM @q) BEGIN SELECT @s = Q FROM @q WHERE Id = @i; BEGIN TRY EXEC (@s) END TRY BEGIN CATCH INSERT @r VALUES (@i, ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE()) END CATCH; SET @i += 1 END;
                    SELECT * FROM @r ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "8120", "16", "1"],
                vec!["2", "8121", "16", "1"],
                vec!["3", "8127", "16", "1"],
                vec!["4", "8120", "16", "1"],
                vec!["5", "8120", "16", "1"],
                vec!["6", "8120", "16", "1"],
                vec!["7", "145", "15", "1"],
                vec!["8", "108", "16", "1"],
                vec!["9", "169", "15", "1"],
                vec!["10", "209", "16", "1"],
                vec!["11", "207", "16", "1"],
                vec!["12", "408", "16", "1"],
                vec!["13", "4145", "15", "1"],
                vec!["14", "4145", "15", "1"],
                vec!["15", "4112", "15", "1"],
                vec!["16", "5308", "16", "1"],
                vec!["17", "8133", "16", "1"],
                vec!["18", "4127", "16", "1"],
                vec!["19", "4151", "16", "1"],
                vec!["20", "104", "16", "1"],
                vec!["21", "164", "15", "1"],
            ],
        },
        Scenario {
            name: "grouping_and_sorting_forms_that_are_valid",
            setup: "CREATE TABLE GrvT (Id INT PRIMARY KEY, A INT, B INT, S VARCHAR(5)); INSERT GrvT VALUES (1, 1, 10, 'x'), (2, 1, 20, 'y'), (3, 2, 30, 'x');",
            query: "SELECT A, S, SUM(B), GROUPING(A), GROUPING(S) FROM GrvT GROUP BY A, S WITH ROLLUP ORDER BY GROUPING(A), A, GROUPING(S), S; SELECT S, SUM(B) FROM GrvT GROUP BY S WITH CUBE ORDER BY 2;
                    SELECT Id, (SELECT TOP 1 i.Id FROM GrvT i ORDER BY ABS(i.B - o.B - 11), i.Id) FROM GrvT o ORDER BY Id; SELECT B AS A FROM GrvT ORDER BY 'A' DESC; SELECT -A AS A, Id FROM GrvT ORDER BY A, Id;
                    SELECT A AS q FROM GrvT UNION SELECT B FROM GrvT ORDER BY A DESC; IF EXISTS (SELECT * FROM GrvT GROUP BY A HAVING COUNT(*) > 1) SELECT 'yes'; SELECT A, SUM(SUM(B)) OVER (ORDER BY GrvT.A) FROM GrvT GROUP BY a ORDER BY A;",
            expected_rows: vec![
                vec!["1", "x", "10", "0", "0"],
                vec!["1", "y", "20", "0", "0"],
                vec!["1", "NULL", "30", "0", "1"],
                vec!["2", "x", "30", "0", "0"],
                vec!["2", "NULL", "30", "0", "1"],
                vec!["NULL", "NULL", "60", "1", "1"],
                vec!["y", "20"],
                vec!["x", "40"],
                vec!["NULL", "60"],
                vec!["1", "2"],
                vec!["2", "3"],
                vec!["3", "3"],
                vec!["30"],
                vec!["20"],
                vec!["10"],
                vec!["-2", "3"],
                vec!["-1", "1"],
                vec!["-1", "2"],
                vec!["30"],
                vec!["20"],
                vec!["10"],
                vec!["2"],
                vec!["1"],
                vec!["yes"],
                vec!["1", "30"],
                vec!["2", "60"],
            ],
        },
        Scenario {
            name: "order_by_reads_the_output_column_first",
            setup: "CREATE TABLE OrdT (Id INT PRIMARY KEY, A INT, S VARCHAR(5)); INSERT OrdT VALUES (1, 1, 'b'), (2, 2, 'A'), (3, 3, 'c');",
            query: "SELECT -A AS A, Id FROM OrdT ORDER BY A; SELECT TOP 1 -A AS A FROM OrdT ORDER BY A; SELECT -A AS A, Id FROM OrdT ORDER BY A OFFSET 1 ROWS FETCH NEXT 1 ROWS ONLY; SELECT -A AS A FROM OrdT ORDER BY -A;
                    SELECT S AS A, A AS S FROM OrdT ORDER BY A; SELECT -a.A AS A, COUNT(*) FROM OrdT a JOIN OrdT b ON a.Id <= b.Id GROUP BY a.A ORDER BY A; SELECT CASE WHEN A = 3 THEN 0 ELSE A END AS A FROM OrdT ORDER BY OrdT.A;
                    SELECT Id, -A AS A, ROW_NUMBER() OVER (ORDER BY A) FROM OrdT ORDER BY A;",
            expected_rows: vec![
                vec!["-3", "3"], vec!["-2", "2"], vec!["-1", "1"],
                vec!["-3"],
                vec!["-2", "2"],
                vec!["-3"], vec!["-2"], vec!["-1"],
                vec!["A", "2"], vec!["b", "1"], vec!["c", "3"],
                vec!["-3", "1"], vec!["-2", "2"], vec!["-1", "3"],
                vec!["1"], vec!["2"], vec!["0"],
                vec!["3", "-3", "3"], vec!["2", "-2", "2"], vec!["1", "-1", "1"],
            ],
        },
    ]
}
