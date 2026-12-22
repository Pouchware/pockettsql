use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "a_batch_can_be_described_without_running_it",
            setup: "CREATE TABLE dbo.DescT (a INT IDENTITY PRIMARY KEY, b VARCHAR(20), c DECIMAL(9,2) NOT NULL, d AS a + 1, e XML, f DATETIME2(3))",
            query: "SELECT name, system_type_name, max_length, is_nullable, is_identity_column, is_updateable, is_computed_column FROM sys.dm_exec_describe_first_result_set(N'SELECT * FROM dbo.DescT', NULL, 0) ORDER BY column_ordinal;
                    SELECT name, system_type_name, ordinal_in_order_by_list, order_by_is_descending FROM sys.dm_exec_describe_first_result_set(N'DECLARE @t TABLE(q INT); UPDATE dbo.DescT SET b = 1; SELECT b, c + 1 x FROM dbo.DescT ORDER BY b DESC', NULL, 0) ORDER BY column_ordinal;
                    SELECT name, is_hidden, source_table, source_column, is_part_of_unique_key FROM sys.dm_exec_describe_first_result_set(N'SELECT b FROM dbo.DescT WHERE a = @p', N'@p INT', 1) ORDER BY column_ordinal;
                    SELECT name, system_type_name FROM sys.dm_exec_describe_first_result_set(N'INSERT dbo.DescT(c) OUTPUT inserted.a, inserted.c VALUES (1)', NULL, 0) ORDER BY column_ordinal;
                    SELECT column_ordinal, error_number, error_message, error_type_desc FROM sys.dm_exec_describe_first_result_set(N'SELECT nope FROM dbo.DescT', NULL, 0) ORDER BY column_ordinal;
                    SELECT error_number, error_type_desc FROM sys.dm_exec_describe_first_result_set(N'SELECT @p x', NULL, 0);
                    SELECT COUNT(*) FROM dbo.DescT",
            expected_rows: vec![
                vec!["a", "int", "4", "0", "1", "0", "0"],
                vec!["b", "varchar(20)", "20", "1", "0", "1", "0"],
                vec!["c", "decimal(9,2)", "5", "0", "0", "1", "0"],
                vec!["d", "int", "4", "1", "0", "0", "1"],
                vec!["e", "xml", "-1", "1", "0", "1", "0"],
                vec!["f", "datetime2(3)", "7", "1", "0", "1", "0"],
                vec!["b", "varchar(20)", "1", "1"],
                vec!["x", "decimal(10,2)", "NULL", "NULL"],
                vec!["b", "0", "DescT", "b", "0"],
                vec!["a", "1", "DescT", "a", "1"],
                vec!["a", "int"],
                vec!["c", "decimal(9,2)"],
                vec!["0", "207", "Invalid column name 'nope'.", "SYNTAX"],
                vec!["1", "11501", "The batch could not be analyzed because of compile errors.", "SYNTAX"],
                vec!["11521", "UNDECLARED_PARAMETER"],
                vec!["0"],
            ],
        },
        Scenario {
            name: "variance_and_checksum_work_over_a_window",
            setup: "CREATE TABLE dbo.VarWin (id INT, g INT, a INT, f FLOAT);
                    INSERT dbo.VarWin VALUES (1, 1, 7, 0.1), (2, 1, 0, 0.2), (3, 2, 9, 0.3), (4, 2, 4, 1000), (5, 2, NULL, 1)",
            query: "SELECT id, LTRIM(STR(STDEV(a) OVER (), 20, 14)), LTRIM(STR(VAR(a) OVER (PARTITION BY g), 8, 3)),
                        LTRIM(STR(VAR(f) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW), 25, 4)), CHECKSUM_AGG(a) OVER (PARTITION BY g)
                    FROM dbo.VarWin ORDER BY id;
                    SELECT CHECKSUM_AGG(a), STDEV(a) FROM dbo.VarWin WHERE id > 9",
            expected_rows: vec![
                vec!["1", "3.91578004149024", "24.500", "NULL", "7"],
                vec!["2", "3.91578004149024", "24.500", "0.0050", "7"],
                vec!["3", "3.91578004149024", "12.500", "0.0050", "13"],
                vec!["4", "3.91578004149024", "12.500", "499700.0450", "13"],
                vec!["5", "3.91578004149024", "12.500", "499000.5000", "13"],
                vec!["NULL", "NULL"],
            ],
        },
        Scenario {
            name: "a_module_keeps_the_text_of_a_create",
            setup: "EXEC('CREATE OR ALTER VIEW dbo.TxtV AS SELECT 1 AS a')",
            query: "SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.TxtV')); EXEC('alter  VIEW dbo.TxtV AS SELECT 2 AS a'); SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.TxtV'))",
            expected_rows: vec![vec!["CREATE   VIEW dbo.TxtV AS SELECT 1 AS a"], vec!["CREATE  VIEW dbo.TxtV AS SELECT 2 AS a"]],
        },
        Scenario {
            name: "pivot_takes_the_whole_join_on_its_left",
            setup: "CREATE TABLE PvA (id INT, n VARCHAR(9)); CREATE TABLE PvS (aid INT, m INT, amt INT, k1 INT, k2 INT); INSERT PvA VALUES (1, 'x'), (2, 'y'); INSERT PvS VALUES (1, 1, 10, 1, 2), (1, 2, 20, 3, NULL), (2, 1, 5, 4, 5), (1, 1, 3, 6, 7);",
            query: "SELECT * FROM PvA a JOIN (SELECT aid, m, amt FROM PvS) s ON s.aid = a.id PIVOT (SUM(s.amt) FOR s.m IN ([1], [2])) p ORDER BY id;
                    SELECT p.n, p.[1], z.id FROM PvA a CROSS JOIN (SELECT m, amt FROM PvS) s PIVOT (MAX(amt) FOR m IN ([1], [2])) p LEFT JOIN PvA z ON z.id = p.id AND z.id > 1 ORDER BY p.n;
                    SELECT * FROM PvA a JOIN PvS s PIVOT (SUM(amt) FOR m IN ([1], [2])) p ON p.aid = a.id ORDER BY id, k1;
                    SELECT * FROM PvA a JOIN (SELECT aid, k1, k2 FROM PvS WHERE m = 2 OR aid = 2) s ON s.aid = a.id UNPIVOT (v FOR c IN (k1, k2)) u ORDER BY id, c;
                    BEGIN TRY EXEC ('SELECT a.n FROM PvA a JOIN PvS s ON s.aid = a.id PIVOT (SUM(amt) FOR m IN ([1])) p') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_MESSAGE() AS m END CATCH;",
            expected_rows: vec![
                vec!["1", "x", "1", "13", "20"],
                vec!["2", "y", "2", "5", "NULL"],
                vec!["x", "10", "NULL"],
                vec!["y", "10", "2"],
                vec!["1", "x", "1", "1", "2", "10", "NULL"],
                vec!["1", "x", "1", "3", "NULL", "NULL", "20"],
                vec!["1", "x", "1", "6", "7", "3", "NULL"],
                vec!["2", "y", "2", "4", "5", "5", "NULL"],
                vec!["1", "x", "1", "3", "k1"],
                vec!["2", "y", "2", "4", "k1"],
                vec!["2", "y", "2", "5", "k2"],
                vec!["4104", "The multi-part identifier \"a.n\" could not be bound."],
            ],
        },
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
        Scenario {
            name: "xml_is_stored_in_its_canonical_form",
            setup: "CREATE TABLE XmlT (X XML);",
            query: "SELECT CAST(CAST(N'<a></a>' AS XML) AS NVARCHAR(200)); SELECT CAST(CAST(N'<a  b = ''1''  />' AS XML) AS NVARCHAR(200)); SELECT CAST(CAST(N'<a> <b/> </a>' AS XML) AS NVARCHAR(200)); SELECT CAST(CAST(N'<a xml:space=\"preserve\"> <b/> </a>' AS XML) AS NVARCHAR(200)); SELECT CAST(CAST(N'<a><![CDATA[<x>&]]></a>' AS XML) AS NVARCHAR(200)); SELECT CAST(CAST(N'<a>&#65;&quot;&#13;</a>' AS XML) AS NVARCHAR(200)); SELECT CAST(CAST(N'<?xml version=\"1.0\"?><a/>' AS XML) AS NVARCHAR(200)); SELECT CAST(CAST(N'a<b/>c' AS XML) AS NVARCHAR(200)); SELECT CAST(CAST(N'<a b=''\"&#10;''/>' AS XML) AS NVARCHAR(200)); SELECT ISNULL(CAST(TRY_CAST('<a>' AS XML) AS VARCHAR(20)), 'none');
                    DECLARE @x XML = N'<a> <b/> </a>'; SELECT CAST(@x AS NVARCHAR(50)); INSERT XmlT (X) VALUES (N'<a c=''1''></a>'); SELECT CAST(X AS NVARCHAR(50)) FROM XmlT;",
            expected_rows: vec![
                vec!["<a/>"],
                vec!["<a b=\"1\"/>"],
                vec!["<a><b/></a>"],
                vec!["<a xml:space=\"preserve\">&#x20;<b/>&#x20;</a>"],
                vec!["<a>&lt;x&gt;&amp;</a>"],
                vec!["<a>A\"&#x0D;</a>"],
                vec!["<a/>"],
                vec!["a<b/>c"],
                vec!["<a b=\"&quot;&#x0A;\"/>"],
                vec!["none"],
                vec!["<a><b/></a>"],
                vec!["<a c=\"1\"/>"],
            ],
        },
        Scenario {
            name: "xml_and_text_values_that_are_refused",
            setup: "CREATE TABLE XmlT (X XML, T TEXT); INSERT XmlT VALUES ('<a/>', 'a');",
            query: "DECLARE @q TABLE (Id INT IDENTITY, Q NVARCHAR(400)); INSERT @q (Q) VALUES (N'SELECT CAST(N''<a>'' AS XML)'), (N'SELECT CAST(N''<a></b>'' AS XML)'), (N'SELECT CAST(N''<a b=1/>'' AS XML)'), (N'SELECT CAST(N''<a b=\"1\" b=\"2\"/>'' AS XML)'), (N'SELECT CAST(N''<a>&x;</a>'' AS XML)'), (N'SELECT CAST(N''<a>& </a>'' AS XML)'), (N'SELECT CAST(N''<1/>'' AS XML)'), (N'SELECT CAST(N''<a:b/>'' AS XML)'), (N'SELECT CAST(N''<!-- a -- b --><a/>'' AS XML)'), (N'SELECT CAST(N''<a/ >'' AS XML)'), (N'SELECT CAST(N''<a>]]></a>'' AS XML)'), (N'SELECT CAST(N''<!DOCTYPE a><a/>'' AS XML)'), (N'SELECT CAST(N''<?xml version=\"1.0\" encoding=\"utf-8\"?><a/>'' AS XML)'), (N'SELECT CAST(N'' <?xml version=\"1.0\"?><a/>'' AS XML)'), (N'INSERT XmlT (X) VALUES (''<a>'')'), (N'SELECT CAST(CAST(''<abc/>'' AS XML) AS VARCHAR(3))'), (N'SELECT 1 FROM XmlT WHERE X = ''<a/>'''), (N'SELECT 1 FROM XmlT WHERE X = X'), (N'SELECT DISTINCT X FROM XmlT'), (N'SELECT X FROM XmlT ORDER BY X'), (N'SELECT X FROM XmlT UNION SELECT X FROM XmlT'), (N'SELECT COUNT(DISTINCT X) FROM XmlT'), (N'SELECT LEN(X) FROM XmlT'), (N'SELECT 1 FROM XmlT WHERE X LIKE ''a'''), (N'SELECT CONCAT(X, ''a'') FROM XmlT'), (N'SELECT DISTINCT T FROM XmlT'), (N'SELECT 1 FROM XmlT WHERE T = ''a'''), (N'SELECT T FROM XmlT ORDER BY T'), (N'SELECT UPPER(T) FROM XmlT'), (N'SELECT CAST(T AS INT) FROM XmlT'), (N'CREATE INDEX i ON XmlT (X)'), (N'DECLARE @t TEXT');
                    DECLARE @i INT = 1, @s NVARCHAR(400); DECLARE @r TABLE (Id INT, N INT, V INT, T INT);
                    WHILE @i <= (SELECT MAX(Id) FROM @q) BEGIN SELECT @s = Q FROM @q WHERE Id = @i; BEGIN TRY EXEC (@s) END TRY BEGIN CATCH INSERT @r VALUES (@i, ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE()) END CATCH; SET @i += 1 END;
                    SELECT * FROM @r ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "9400", "16", "1"],
                vec!["2", "9436", "16", "1"],
                vec!["3", "9413", "16", "1"],
                vec!["4", "9437", "16", "1"],
                vec!["5", "9448", "16", "1"],
                vec!["6", "9421", "16", "1"],
                vec!["7", "9455", "16", "1"],
                vec!["8", "9459", "16", "1"],
                vec!["9", "9412", "16", "1"],
                vec!["10", "9412", "16", "1"],
                vec!["11", "9454", "16", "1"],
                vec!["12", "6359", "16", "1"],
                vec!["13", "9402", "16", "1"],
                vec!["14", "9438", "16", "1"],
                vec!["15", "9400", "16", "1"],
                vec!["16", "6354", "16", "10"],
                vec!["17", "402", "16", "1"],
                vec!["18", "305", "16", "1"],
                vec!["19", "421", "16", "1"],
                vec!["20", "305", "16", "1"],
                vec!["21", "5335", "16", "1"],
                vec!["22", "8117", "16", "2"],
                vec!["23", "8116", "16", "1"],
                vec!["24", "8116", "16", "1"],
                vec!["25", "257", "16", "3"],
                vec!["26", "421", "16", "1"],
                vec!["27", "402", "16", "1"],
                vec!["28", "306", "16", "2"],
                vec!["29", "8116", "16", "1"],
                vec!["30", "529", "16", "1"],
                vec!["31", "1977", "16", "1"],
                vec!["32", "2739", "16", "1"],
            ],
        },
        Scenario {
            name: "explicit_identity_values_and_value_counts",
            setup: "CREATE TABLE IdnT (Id INT IDENTITY PRIMARY KEY, N INT NOT NULL, S VARCHAR(5)); INSERT IdnT (N) VALUES (1);",
            query: "DECLARE @q TABLE (Id INT IDENTITY, Q NVARCHAR(400)); INSERT @q (Q) VALUES (N'SELECT CAST(''01020304050607080910111213141516'' AS UNIQUEIDENTIFIER)'), (N'SELECT CAST('' 01020304-0506-0708-0910-111213141516'' AS UNIQUEIDENTIFIER)'), (N'SELECT CAST(''{01020304-0506-0708-0910-111213141516'' AS UNIQUEIDENTIFIER)'), (N'INSERT IdnT (Id, N) VALUES (5, 1)'), (N'INSERT IdnT (Id, N) VALUES (1, NULL)'), (N'INSERT IdnT (Id, N) SELECT 6, 1'), (N'INSERT IdnT (Id, N) VALUES (DEFAULT, 1)'), (N'DECLARE @t TABLE (Id INT IDENTITY, N INT); INSERT @t (Id) VALUES (1)'), (N'INSERT IdnT (N) VALUES (1, 2)'), (N'INSERT IdnT (N, S) VALUES (1)'), (N'INSERT IdnT VALUES (1, ''a''), (2)'), (N'INSERT IdnT VALUES (1, ''a'', 3)'), (N'INSERT IdnT VALUES (1, ''a'', 3, 4)'), (N'SELECT 1 FROM IdnT WHERE S LIKE ''a'' ESCAPE ''ab''');
                    DECLARE @i INT = 1, @s NVARCHAR(400); DECLARE @r TABLE (Id INT, N INT, V INT, T INT);
                    WHILE @i <= (SELECT MAX(Id) FROM @q) BEGIN SELECT @s = Q FROM @q WHERE Id = @i; BEGIN TRY EXEC (@s) END TRY BEGIN CATCH INSERT @r VALUES (@i, ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE()) END CATCH; SET @i += 1 END;
                    SELECT * FROM @r ORDER BY Id; SELECT Id, N, S FROM IdnT; SELECT CAST('{01020304-0506-0708-0910-111213141516}' AS UNIQUEIDENTIFIER), CAST('01020304-0506-0708-0910-111213141516 and more' AS UNIQUEIDENTIFIER);
                    BEGIN TRY UPDATE IdnT SET N = NULL END TRY BEGIN CATCH SELECT REPLACE(ERROR_MESSAGE(), DB_NAME(), 'db') END CATCH;",
            expected_rows: vec![
                vec!["1", "8169", "16", "2"],
                vec!["2", "8169", "16", "2"],
                vec!["3", "8169", "16", "2"],
                vec!["4", "544", "16", "1"],
                vec!["5", "544", "16", "1"],
                vec!["6", "544", "16", "1"],
                vec!["7", "339", "16", "1"],
                vec!["8", "1077", "16", "1"],
                vec!["9", "110", "15", "1"],
                vec!["10", "109", "15", "1"],
                vec!["11", "10709", "16", "1"],
                vec!["12", "8101", "16", "1"],
                vec!["13", "8101", "16", "1"],
                vec!["1", "1", "NULL"],
                vec!["01020304-0506-0708-0910-111213141516", "01020304-0506-0708-0910-111213141516"],
                vec!["Cannot insert the value NULL into column 'N', table 'db.dbo.IdnT'; column does not allow nulls. UPDATE fails."],
            ],
        },
        Scenario {
            name: "function_argument_counts_and_types",
            setup: "",
            query: "DECLARE @q TABLE (Id INT IDENTITY, Q NVARCHAR(400)); INSERT @q (Q) VALUES (N'SELECT LEN()'), (N'SELECT LEFT(''a'')'), (N'SELECT ROUND(1)'), (N'SELECT TRIM()'), (N'SELECT CHOOSE(1)'), (N'SELECT CHECKSUM()'), (N'SELECT DATEADD(foo,1,GETDATE())'), (N'SELECT DATEPART(''day'',GETDATE())'), (N'SELECT LEFT(''abc'',-1)'), (N'SELECT SUBSTRING(''abc'',1,-1)'), (N'SELECT SQRT(''x'')'), (N'SELECT ABS(GETDATE())'), (N'SELECT POWER(10,10)'), (N'SELECT FORMAT(''a'',''N'')'), (N'SELECT *'), (N'SELECT CHOOSE(1,''a'',1)'), (N'SELECT DATEDIFF(iso_week,GETDATE(),GETDATE())'), (N'SELECT DATEADD(tzoffset,1,GETDATE())'), (N'SELECT DATE_BUCKET(hour,1,CAST(''20240105'' AS DATE))');
                    DECLARE @i INT = 1, @s NVARCHAR(400); DECLARE @r TABLE (Id INT, N INT, V INT, T INT, M NVARCHAR(300));
                    WHILE @i <= (SELECT MAX(Id) FROM @q) BEGIN SELECT @s = Q FROM @q WHERE Id = @i; BEGIN TRY EXEC (@s) END TRY BEGIN CATCH INSERT @r VALUES (@i, ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE()) END CATCH; SET @i += 1 END;
                    SELECT * FROM @r ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "174", "15", "1", "The len function requires 1 argument(s)."],
                vec!["2", "174", "15", "1", "The left function requires 2 argument(s)."],
                vec!["3", "189", "15", "1", "The round function requires 2 to 3 arguments."],
                vec!["4", "189", "15", "1", "The Trim function requires 1 to 3 arguments."],
                vec!["5", "1076", "15", "1", "Function 'choose' requires at least 2 argument(s)."],
                vec!["6", "1076", "15", "1", "Function 'checksum' requires at least 1 argument(s)."],
                vec!["7", "155", "15", "1", "'foo' is not a recognized dateadd option."],
                vec!["8", "1023", "15", "1", "Invalid parameter 1 specified for datepart."],
                vec!["9", "536", "16", "6", "Invalid length parameter passed to the left function."],
                vec!["10", "536", "16", "8", "Invalid length parameter passed to the substring function."],
                vec!["11", "8114", "16", "5", "Error converting data type varchar to float."],
                vec!["12", "257", "16", "3", "Implicit conversion from data type datetime to float is not allowed. Use the CONVERT function to run this query."],
                vec!["13", "232", "16", "3", "Arithmetic overflow error for type int, value = 10000000000.000000."],
                vec!["14", "8116", "16", "1", "Argument data type varchar is invalid for argument 1 of format function."],
                vec!["15", "263", "16", "1", "Must specify table to select from."],
                vec!["16", "245", "16", "1", "Conversion failed when converting the varchar value 'a' to data type int."],
                vec!["17", "9806", "16", "2", "The datepart iso_week is not supported by date function datediff."],
                vec!["18", "9810", "16", "0", "The datepart tzoffset is not supported by date function dateadd for data type datetime."],
                vec!["19", "9810", "16", "1", "The datepart hour is not supported by date function Date_Bucket for data type date."],
            ],
        },
        Scenario {
            name: "numeric_and_date_functions_convert_their_input",
            setup: "",
            query: "SELECT ABS('5') AS a, CAST(ROUND('1.55', 1) AS DECIMAL(5,1)) AS b, CEILING('1.5') AS c, FLOOR(N'2.7') AS d, POWER('2', 3) AS e; SELECT DATEADD(weekday, 1, CAST('20240105' AS DATE)) AS a, DATENAME(tzoffset, CAST('2024-01-01 00:00 -02:30' AS DATETIMEOFFSET)) AS b, STUFF('abc', 2, 1, 'xyz') AS c, CHOOSE(3, N'a', 'bcd', 'e') AS d, CHOOSE(2, '7', 1) + 1 AS e;",
            expected_rows: vec![
                vec!["5", "1.6", "2", "2", "8"],
                vec!["2024-01-06", "-02:30", "axyzc", "e", "2"],
            ],
        },
        Scenario {
            name: "date_bucket_keeps_the_type_of_its_input",
            setup: "",
            query: "SELECT CAST(DATE_BUCKET(day, 1, CAST('2024-01-05 01:00 +05:00' AS DATETIMEOFFSET(0))) AS VARCHAR(40)) AS a, CAST(DATE_BUCKET(hour, 2, CAST('12:30' AS TIME(0))) AS VARCHAR(20)) AS b, DATE_BUCKET(month, 1, CAST('20240229' AS DATE), CAST('20230131' AS DATE)) AS c, DATE_BUCKET(month, 3, CAST('18990615' AS DATE)) AS d;",
            expected_rows: vec![
                vec!["2024-01-04 05:00:00 +05:00", "12:00:00", "2024-02-29", "1899-04-01"],
            ],
        },
        Scenario {
            name: "parse_reads_text_in_its_culture",
            setup: "",
            query: "SELECT PARSE('01/02/2024' AS DATE) AS a, PARSE('01/02/2024' AS DATE USING 'en-GB') AS b, PARSE('16.05.2024' AS DATE USING 'tr-TR') AS c, PARSE('16 mai 2024' AS DATE USING 'fr-FR') AS d; SELECT PARSE('1.234,56' AS DECIMAL(10,2) USING 'de-DE') AS a, PARSE('1,234' AS INT) AS b, PARSE('(5)' AS MONEY) AS c, PARSE('5-' AS INT) AS d; SELECT TRY_PARSE('abc' AS INT) AS a, TRY_PARSE('31/12/2024' AS DATE USING 'en-US') AS b, TRY_PARSE('31/12/2024' AS DATE USING 'en-GB') AS c, CAST(TRY_PARSE('300' AS TINYINT) AS INT) AS d;
                    DECLARE @q TABLE (Id INT IDENTITY, Q NVARCHAR(400)); INSERT @q (Q) VALUES (N'SELECT PARSE(''abc'' AS INT)'), (N'SELECT PARSE('''' AS DATE USING ''en-US'')'), (N'SELECT PARSE(''5'' AS VARCHAR(5))'), (N'SELECT PARSE(5 AS INT)'), (N'SELECT PARSE(''5'' AS INT USING NULL)');
                    DECLARE @i INT = 1, @s NVARCHAR(400); DECLARE @r TABLE (Id INT, N INT, V INT, T INT, M NVARCHAR(300));
                    WHILE @i <= (SELECT MAX(Id) FROM @q) BEGIN SELECT @s = Q FROM @q WHERE Id = @i; BEGIN TRY EXEC (@s) END TRY BEGIN CATCH INSERT @r VALUES (@i, ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE()) END CATCH; SET @i += 1 END;
                    SELECT * FROM @r ORDER BY Id;",
            expected_rows: vec![
                vec!["2024-01-02", "2024-02-01", "2024-05-16", "2024-05-16"],
                vec!["1234.56", "1234", "-5.0000", "-5"],
                vec!["NULL", "NULL", "2024-12-31", "NULL"],
                vec!["1", "9819", "16", "1", "Error converting string value 'abc' into data type int using culture ''."],
                vec!["2", "9819", "16", "1", "Error converting string value '' into data type date using culture 'en-US'."],
                vec!["3", "10761", "15", "2", "Invalid data type varchar in function PARSE."],
                vec!["4", "8116", "16", "1", "Argument data type int is invalid for argument 1 of parse function."],
                vec!["5", "9818", "16", "1", "The culture parameter 'NULL' provided in the function call is not supported."],
            ],
        },
        Scenario {
            name: "row_limits_take_whole_numbers",
            setup: "",
            query: "DECLARE @q TABLE (Id INT IDENTITY, Q NVARCHAR(400)); INSERT @q (Q) VALUES (N'DECLARE @n INT = -1; SELECT TOP (@n) 1 AS a'), (N'DECLARE @n INT; SELECT TOP (@n) 1 AS a'), (N'DECLARE @n FLOAT = 1; SELECT TOP (@n) 1 AS a'), (N'SELECT TOP (''1'') 1 AS a'), (N'SELECT TOP (101) PERCENT 1 AS a'), (N'SELECT 1 AS a ORDER BY a OFFSET -1 ROWS'), (N'SELECT 1 AS a ORDER BY a OFFSET 0 ROWS FETCH NEXT 0 ROWS ONLY'), (N'DECLARE @n BIT = 1; SELECT 1 AS a ORDER BY a OFFSET @n ROWS');
                    DECLARE @i INT = 1, @s NVARCHAR(400); DECLARE @r TABLE (Id INT, N INT, V INT, T INT, M NVARCHAR(300));
                    WHILE @i <= (SELECT MAX(Id) FROM @q) BEGIN SELECT @s = Q FROM @q WHERE Id = @i; BEGIN TRY EXEC (@s) END TRY BEGIN CATCH INSERT @r VALUES (@i, ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE()) END CATCH; SET @i += 1 END;
                    SELECT * FROM @r ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "127", "15", "1", "A TOP N or FETCH rowcount value may not be negative."],
                vec!["2", "1014", "15", "1", "A TOP or FETCH clause contains an invalid value."],
                vec!["3", "1060", "15", "1", "The number of rows provided for a TOP or FETCH clauses row count parameter must be an integer."],
                vec!["4", "1060", "15", "1", "The number of rows provided for a TOP or FETCH clauses row count parameter must be an integer."],
                vec!["5", "1031", "15", "1", "Percent values must be between 0 and 100."],
                vec!["6", "10742", "15", "1", "The offset specified in a OFFSET clause may not be negative."],
                vec!["7", "10744", "15", "1", "The number of rows provided for a FETCH clause must be greater then zero."],
                vec!["8", "10743", "15", "1", "The number of rows provided for a OFFSET clause must be an integer."],
            ],
        },
        Scenario {
            name: "varchar_keeps_the_characters_of_its_code_page",
            setup: "",
            query: "CREATE TABLE #cp (Id INT, L VARCHAR(20), T VARCHAR(20) COLLATE Turkish_CI_AS, G VARCHAR(20) COLLATE Greek_CI_AS, U VARCHAR(20) COLLATE Latin1_General_100_CI_AS_SC_UTF8);
                    INSERT #cp VALUES (1, N'ışĞİ é', N'ışĞİ é', N'Ωmega ş', N'ışΩ日'), (2, 'ış', 'ış', 'ış', 'ış');
                    SELECT Id, L, T, G, U, DATALENGTH(U) AS N FROM #cp ORDER BY Id;
                    SELECT CONVERT(VARCHAR(40), CAST(T AS VARBINARY(20)), 2) AS a, CONVERT(VARCHAR(40), CAST(U AS VARBINARY(20)), 2) AS b, ASCII(T) AS c, CONVERT(VARCHAR(40), HASHBYTES('MD5', T), 2) AS d FROM #cp ORDER BY Id;
                    SELECT 'ş' AS a, N'ş' AS b, CAST(N'ş€日' AS VARCHAR(5)) AS c, ASCII('€') AS d, CHAR(128) AS e, CONVERT(VARCHAR(40), HASHBYTES('MD5', 'é'), 2) AS f;
                    DECLARE @v VARCHAR(10) = N'ışĞ'; UPDATE #cp SET L = T, T = N'ğ' + @v WHERE Id = 1; SELECT L, T, T + 'x' AS X, (SELECT MAX(T) FROM #cp WHERE Id = 1) AS M FROM #cp WHERE Id = 1;",
            expected_rows: vec![
                vec!["1", "isGI é", "ışĞİ é", "Ωmega s", "ışΩ日", "9"],
                vec!["2", "is", "is", "is", "is", "2"],
                vec!["FDFED0DD20E9", "C4B1C59FCEA9E697A5", "253", "2992DFF1C242C24B5861145FFD31AD1F"],
                vec!["6973", "6973", "105", "A2A551A6458A8DE22446CC76D639A9E9"],
                vec!["s", "ş", "s€?", "128", "€", "3406877694691DDD1DFB0ACA54681407"],
                vec!["isGI é", "ğisG", "ğisGx", "ğisG"],
            ],
        },
        Scenario {
            name: "collations_have_the_names_and_properties_of_the_server",
            setup: "",
            query: "SELECT CAST(COLLATIONPROPERTY(c, 'CodePage') AS INT) AS a, CAST(COLLATIONPROPERTY(c, 'LCID') AS INT) AS b, CAST(COLLATIONPROPERTY(c, 'ComparisonStyle') AS INT) AS s, CAST(COLLATIONPROPERTY(c, 'Version') AS INT) AS v, CONVERT(VARCHAR(20), CAST(COLLATIONPROPERTY(c, 'TDSCollation') AS VARBINARY(5)), 2) AS t FROM (VALUES (1, 'Turkish_100_CI_AS_SC_UTF8'), (2, 'german_phonebook_cs_ai_ks'), (3, 'SQL_Latin1_General_CP850_BIN2'), (4, 'Turkish_CI')) q(i, c) ORDER BY i;
                    SELECT COUNT(*) AS n FROM sys.fn_helpcollations() WHERE name LIKE 'Turkish%';
                    SELECT description AS d FROM sys.fn_helpcollations() WHERE name IN ('Turkish_CI_AS', 'SQL_Latin1_General_CP1_CI_AS', 'Japanese_XJIS_140_CS_AS_KS_WS_VSS') ORDER BY name;",
            expected_rows: vec![
                vec!["65001", "1055", "196609", "2", "1F04D02400"],
                vec!["1252", "66567", "131074", "0", "0704A10000"],
                vec!["850", "1033", "0", "0", "0904000228"],
                vec!["NULL", "NULL", "NULL", "NULL", "NULL"],
                vec!["68"],
                vec!["Japanese-XJIS-140, case-sensitive, accent-sensitive, kanatype-sensitive, width-sensitive, supplementary characters, variation selector sensitive"],
                vec!["Latin1-General, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive for Unicode Data, SQL Server Sort Order 52 on Code Page 1252 for non-Unicode Data"],
                vec!["Turkish, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive"],
            ],
        },
        Scenario {
            name: "text_with_two_collations_has_no_common_one",
            setup: "",
            query: "CREATE TABLE #cc (T VARCHAR(9) COLLATE Turkish_CI_AS, G VARCHAR(9) COLLATE Greek_CI_AS);
                    DECLARE @q TABLE (Id INT IDENTITY, Q NVARCHAR(400)); INSERT @q (Q) VALUES (N'SELECT * FROM #cc WHERE T = G'), (N'SELECT * FROM #cc WHERE T LIKE G'), (N'SELECT T + G FROM #cc'), (N'SELECT T FROM #cc UNION SELECT G FROM #cc'), (N'SELECT T FROM #cc UNION ALL SELECT G FROM #cc'), (N'SELECT COALESCE(T, G) FROM #cc'), (N'SELECT T COLLATE Klingon_CI_AS FROM #cc');
                    DECLARE @i INT = 1, @s NVARCHAR(400); DECLARE @r TABLE (Id INT, N INT, V INT, T INT, M NVARCHAR(300));
                    WHILE @i <= (SELECT MAX(Id) FROM @q) BEGIN SELECT @s = Q FROM @q WHERE Id = @i; BEGIN TRY EXEC (@s) END TRY BEGIN CATCH INSERT @r VALUES (@i, ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE()) END CATCH; SET @i += 1 END;
                    SELECT * FROM @r ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "468", "16", "9", "Cannot resolve the collation conflict between \"Greek_CI_AS\" and \"Turkish_CI_AS\" in the equal to operation."],
                vec!["2", "468", "16", "9", "Cannot resolve the collation conflict between \"Greek_CI_AS\" and \"Turkish_CI_AS\" in the like operation."],
                vec!["3", "457", "16", "1", "Implicit conversion of varchar value to varchar cannot be performed because the collation of the value is unresolved due to a collation conflict between \"Greek_CI_AS\" and \"Turkish_CI_AS\" in add operator."],
                vec!["4", "468", "16", "9", "Cannot resolve the collation conflict between \"Greek_CI_AS\" and \"Turkish_CI_AS\" in the UNION operation."],
                vec!["5", "457", "16", "1", "Implicit conversion of varchar value to varchar cannot be performed because the collation of the value is unresolved due to a collation conflict between \"Greek_CI_AS\" and \"Turkish_CI_AS\" in UNION ALL operator."],
                vec!["6", "457", "16", "1", "Implicit conversion of varchar value to varchar cannot be performed because the collation of the value is unresolved due to a collation conflict between \"Greek_CI_AS\" and \"Turkish_CI_AS\" in CASE operator."],
                vec!["7", "448", "16", "1", "Invalid collation 'Klingon_CI_AS'."],
            ],
        },
        Scenario {
            name: "exec_takes_the_name_from_a_variable_and_runs_in_the_named_database",
            setup: "DROP DATABASE IF EXISTS PtCorpusOther;\nGO\nCREATE DATABASE PtCorpusOther;\nGO\nCREATE PROC dbo.PtNamed @x INT = 1, @o INT = 0 OUTPUT AS SELECT @x AS x; SET @o = 9; RETURN 4;",
            query: "DECLARE @p SYSNAME = 'PtNamed', @r INT, @o INT; EXEC @p; EXEC @r = @p 5, @o OUTPUT; SELECT @r AS r, @o AS o;
                    SET @p = N'[dbo].[PtNamed]'; EXECUTE @p @x = 3; SET @p = N'sp_executesql'; EXEC @p N'SELECT @a AS a', N'@a INT', 7;
                    BEGIN TRY SET @p = N'nosuch'; EXEC @p END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_MESSAGE() AS m END CATCH;
                    BEGIN TRY SET @p = N'a.b.c.d.e'; EXEC @p END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_MESSAGE() AS m END CATCH;
                    EXEC PtCorpusOther..sp_executesql N'CREATE TABLE dbo.T (A INT); INSERT T VALUES (7); EXEC (''CREATE PROC dbo.P @x INT AS SELECT DB_NAME() AS d, A + @x AS a FROM T'')';
                    EXEC PtCorpusOther.dbo.P 1; SET @p = N'PtCorpusOther..P'; EXEC @p 2; SELECT A FROM PtCorpusOther.dbo.T;
                    EXEC ('USE PtCorpusOther; SELECT DB_NAME() AS d'); EXEC ('SELECT N''ş日'' AS u, ''ş日'' AS v'); SELECT CASE DB_NAME() WHEN 'PtCorpusOther' THEN 1 ELSE 0 END AS other;
                    DROP PROC dbo.PtNamed; DROP DATABASE PtCorpusOther;",
            expected_rows: vec![
                vec!["1"],
                vec!["5"],
                vec!["4", "9"],
                vec!["3"],
                vec!["7"],
                vec!["2812", "Could not find stored procedure 'nosuch'."],
                vec!["203", "The name 'a.b.c.d.e' is not a valid identifier."],
                vec!["PtCorpusOther", "8"],
                vec!["PtCorpusOther", "9"],
                vec!["7"],
                vec!["PtCorpusOther"],
                vec!["ş日", "s?"],
                vec!["0"],
            ],
        },
        Scenario {
            name: "names_ignore_the_case_of_every_letter",
            setup: "",
            query: "CREATE TABLE #Şube (Ünvan INT, Çap INT); INSERT #ŞUBE (ünvan, ÇAP) VALUES (1, 2), (3, 4); UPDATE #şube SET ÇAP += 1 WHERE ÜNVAN = 1; CREATE INDEX Öx ON #Şube (çap); DROP INDEX ÖX ON #şube;
                    DECLARE @Ş INT = 1; WITH Çe AS (SELECT Ünvan, Çap FROM #Şube) SELECT ş.ÇAP AS a, SUM(ş.ünvan) AS b FROM çe Ş WHERE ünvan = @ş GROUP BY ş.çap ORDER BY ÇAP;
                    SELECT Ünvan AS Büyük FROM #Şube ORDER BY BÜYÜK DESC;",
            expected_rows: vec![
                vec!["3", "1"],
                vec!["3"],
                vec!["1"],
            ],
        },
        Scenario {
            name: "a_turkish_database_compares_and_stores_like_the_server",
            setup: "DROP DATABASE IF EXISTS PtCorpusTr;\nGO\nCREATE DATABASE PtCorpusTr COLLATE Turkish_CI_AS;",
            query: "SELECT CAST(DATABASEPROPERTYEX('PtCorpusTr', 'Collation') AS NVARCHAR(40)) AS a, (SELECT collation_name FROM sys.databases WHERE name = 'PtCorpusTr') AS b;
                    EXEC ('USE PtCorpusTr; CREATE TABLE dbo.K (V VARCHAR(9) NOT NULL PRIMARY KEY, C AS UPPER(V), D VARCHAR(9) DEFAULT ''ışı''); INSERT K (V) VALUES (''ip''), (''IP'')');
                    EXEC ('USE PtCorpusTr; SELECT V, C, D FROM K ORDER BY V; SELECT V FROM K WHERE V = ''İP''; SELECT UPPER(''iı'') AS a, LOWER(''Iİ'') AS b, ''ş'' AS c, CASE WHEN ''i'' = ''I'' THEN 1 ELSE 0 END AS d, ASCII(''ğ'') AS e, PATINDEX(''%ı%'', ''AI'') AS f');
                    EXEC ('USE PtCorpusTr; DECLARE @v VARCHAR(9) = ''iş''; DECLARE @t TABLE (V VARCHAR(9)); INSERT @t VALUES (''İP''), (@v); SELECT UPPER(t.V) AS a, K.V AS b FROM @t t LEFT JOIN K ON K.V = t.V ORDER BY t.V');
                    EXEC ('USE PtCorpusTr; CREATE TABLE #d (V VARCHAR(9) COLLATE DATABASE_DEFAULT, W VARCHAR(9)); INSERT #d VALUES (''IP'', ''IP''); SELECT K.D AS a, d.W AS b FROM #d d JOIN K ON K.V = d.V');
                    BEGIN TRY EXEC ('USE PtCorpusTr; CREATE TABLE #d (W VARCHAR(9)); SELECT 1 FROM #d d JOIN K ON K.V = d.W') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_MESSAGE() AS m END CATCH;
                    BEGIN TRY EXEC ('USE PtCorpusTr; CREATE TABLE dbo.I (ID INT); EXEC (''SELECT id FROM dbo.I'')') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_MESSAGE() AS m END CATCH;
                    BEGIN TRY EXEC ('USE PtCorpusTr; SELECT ID FROM dbo.i') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_MESSAGE() AS m END CATCH;
                    DROP DATABASE PtCorpusTr;",
            expected_rows: vec![
                vec!["Turkish_CI_AS", "Turkish_CI_AS"],
                vec!["IP", "IP", "ışı"],
                vec!["ip", "İP", "ışı"],
                vec!["ip"],
                vec!["İI", "ıi", "ş", "0", "240", "2"],
                vec!["İP", "ip"],
                vec!["İŞ", "NULL"],
                vec!["ışı", "IP"],
                vec!["468", "Cannot resolve the collation conflict between \"SQL_Latin1_General_CP1_CI_AS\" and \"Turkish_CI_AS\" in the equal to operation."],
                vec!["207", "Invalid column name 'id'."],
                vec!["208", "Invalid object name 'dbo.i'."],
            ],
        },
        Scenario {
            name: "a_fetch_count_must_be_positive",
            setup: "",
            query: "DECLARE @q TABLE (Id INT IDENTITY, Q NVARCHAR(400)); INSERT @q (Q) VALUES (N'DECLARE @o INT = 0, @n INT = 0; SELECT 1 AS a ORDER BY a OFFSET @o ROWS FETCH NEXT @n ROWS ONLY'), (N'DECLARE @n INT = -1; SELECT 1 AS a ORDER BY a OFFSET 0 ROWS FETCH NEXT @n ROWS ONLY'), (N'DECLARE @n INT = 0; SELECT 1 AS a ORDER BY a OFFSET 1 ROWS FETCH NEXT @n ROWS ONLY');
                    DECLARE @i INT = 1, @s NVARCHAR(400); DECLARE @r TABLE (Id INT, N INT, V INT, T INT, M NVARCHAR(300));
                    WHILE @i <= (SELECT MAX(Id) FROM @q) BEGIN SELECT @s = Q FROM @q WHERE Id = @i; BEGIN TRY EXEC (@s) END TRY BEGIN CATCH INSERT @r VALUES (@i, ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE()) END CATCH; SET @i += 1 END;
                    SELECT * FROM @r ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "10744", "15", "1", "The number of rows provided for a FETCH clause must be greater then zero."],
                vec!["2", "127", "15", "1", "A TOP N or FETCH rowcount value may not be negative."],
                vec!["3", "10744", "15", "1", "The number of rows provided for a FETCH clause must be greater then zero."],
            ],
        },
        Scenario {
            name: "format_shows_numbers_like_dotnet",
            setup: "",
            query: "SELECT FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), 'N') AS c0, FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), 'C') AS c1, FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), 'P1') AS c2, FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), 'E2') AS c3, FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), 'G') AS c4, FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), '0.##') AS c5, FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), '#,##0;(#,##0)') AS c6, FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), '000000') AS c7, FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), '0 \"TL\"') AS c8, FORMAT(CAST(-1234.5 AS DECIMAL(10,3)), 'D') AS c9; SELECT FORMAT(CAST(255 AS INT), 'D5') AS c0, FORMAT(CAST(255 AS INT), 'X4') AS c1, FORMAT(CAST(255 AS INT), 'x') AS c2, FORMAT(CAST(255 AS INT), 'N0') AS c3, FORMAT(CAST(255 AS INT), 'R') AS c4, FORMAT(CAST(255 AS INT), '(000) 000') AS c5, FORMAT(CAST(255 AS INT), '0,') AS c6, FORMAT(CAST(255 AS INT), '#%') AS c7, FORMAT(CAST(255 AS INT), '\"no. \"0') AS c8; SELECT FORMAT(CAST(1234567.891 AS FLOAT), 'G4') AS c0, FORMAT(CAST(1234567.891 AS FLOAT), 'R') AS c1, FORMAT(CAST(1234567.891 AS FLOAT), '0.00E+00') AS c2, FORMAT(CAST(1234567.891 AS FLOAT), '#,##0.0,') AS c3, FORMAT(CAST(1234567.891 AS FLOAT), 'C') AS c4, FORMAT(CAST(1234567.891 AS FLOAT), '#,#.##') AS c5; SELECT FORMAT($1234.5, 'C', 'tr-TR') AS c0, FORMAT($1234.5, 'C', 'de-DE') AS c1, FORMAT($1234.5, 'C', 'ja-JP') AS c2, FORMAT($1234.5, 'C', 'en-GB') AS c3, FORMAT($1234.5, 'C', 'fr-FR') AS c4, FORMAT($1234.5, 'C', 'en-IN') AS c5, FORMAT($1234.5, 'N1', 'de-CH') AS c6, FORMAT($1234.5, 'P', 'tr-TR') AS c7;",
            expected_rows: vec![
                vec!["-1,234.50", "($1,234.50)", "-123,450.0%", "-1.23E+003", "-1234.500", "-1234.5", "(1,235)", "-001235", "-1235 TL", "NULL"],
                vec!["00255", "00FF", "ff", "255", "NULL", "(000) 255", "0", "25500%", "no. 255"],
                vec!["1.235E+06", "1234567.891", "1.23E+06", "1,234,567.9", "$1,234,567.89", "1,234,567.89"],
                vec!["₺1.234,50", "1.234,50 €", "¥1,235", "£1,234.50", "1\u{a0}234,50 €", "₹ 1,234.50", "1’234.5", "%123.450,00"],
            ],
        },
        Scenario {
            name: "format_shows_dates_in_a_culture",
            setup: "",
            query: "SELECT FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'd') AS c0, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'D') AS c1, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 't') AS c2, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'T') AS c3, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'g') AS c4, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'G') AS c5, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'f') AS c6, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'F') AS c7, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'M') AS c8, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'Y') AS c9, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 's') AS c10, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'o') AS c11, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'u') AS c12, FORMAT(CAST('2024-03-05 14:07:09.120' AS DATETIME2(3)), 'R') AS c13; SELECT FORMAT(CAST('20240305' AS DATE), 'd', 'tr-TR') AS c0, FORMAT(CAST('20240305' AS DATE), 'D', 'tr-TR') AS c1, FORMAT(CAST('20240305' AS DATE), 'D', 'de-DE') AS c2, FORMAT(CAST('20240305' AS DATE), 'd MMMM', 'ru-RU') AS c3, FORMAT(CAST('20240305' AS DATE), 'MMMM yyyy', 'ru-RU') AS c4, FORMAT(CAST('20240305' AS DATE), 'D', 'ja-JP') AS c5, FORMAT(CAST('20240305' AS DATE), 'd', 'sv-SE') AS c6, FORMAT(CAST('20240305' AS DATE), 'dddd', 'fr-FR') AS c7, FORMAT(CAST('20240305' AS DATE), 'ddd dd MMM yy', 'es-ES') AS c8; SELECT FORMAT(CAST('2024-03-05 14:07:09 +03:00' AS DATETIMEOFFSET(0)), 'yyyy-MM-ddTHH:mm:sszzz') AS c0, FORMAT(CAST('2024-03-05 14:07:09 +03:00' AS DATETIMEOFFSET(0)), 'o') AS c1, FORMAT(CAST('2024-03-05 14:07:09 +03:00' AS DATETIMEOFFSET(0)), 'h:mm tt') AS c2, FORMAT(CAST('2024-03-05 14:07:09 +03:00' AS DATETIMEOFFSET(0)), '%d') AS c3, FORMAT(CAST('2024-03-05 14:07:09 +03:00' AS DATETIMEOFFSET(0)), 'x') AS c4, FORMAT(CAST('2024-03-05 14:07:09 +03:00' AS DATETIMEOFFSET(0)), 'H') AS c5; SELECT FORMAT(CAST('04:07:09.12' AS TIME(2)), 'hh\\:mm') AS c0, FORMAT(CAST('04:07:09.12' AS TIME(2)), 'g') AS c1, FORMAT(CAST('04:07:09.12' AS TIME(2)), 'c') AS c2, FORMAT(CAST('04:07:09.12' AS TIME(2)), 'hh:mm') AS c3, FORMAT(CAST('04:07:09.12' AS TIME(2)), 'hh\\:mm\\:ss\\.ff') AS c4;",
            expected_rows: vec![
                vec!["3/5/2024", "Tuesday, March 5, 2024", "2:07 PM", "2:07:09 PM", "3/5/2024 2:07 PM", "3/5/2024 2:07:09 PM", "Tuesday, March 5, 2024 2:07 PM", "Tuesday, March 5, 2024 2:07:09 PM", "March 5", "March 2024", "2024-03-05T14:07:09", "2024-03-05T14:07:09.1200000", "2024-03-05 14:07:09Z", "Tue, 05 Mar 2024 14:07:09 GMT"],
                vec!["5.03.2024", "5 Mart 2024 Salı", "Dienstag, 5. März 2024", "5 марта", "Март 2024", "2024年3月5日", "2024-03-05", "mardi", "ma. 05 mar. 24"],
                vec!["2024-03-05T14:07:09+03:00", "2024-03-05T14:07:09.0000000+03:00", "2:07 PM", "5", "NULL", "NULL"],
                vec!["04:07", "4:07:09.12", "04:07:09.1200000", "NULL", "04:07:09.12"],
            ],
        },
        Scenario {
            name: "format_refuses_wrong_arguments",
            setup: "",
            query: "DECLARE @q TABLE (Id INT IDENTITY, Q NVARCHAR(400)); INSERT @q (Q) VALUES (N'SELECT FORMAT(''5'', ''N'')'), (N'SELECT FORMAT(5, NULL)'), (N'SELECT FORMAT(5, 1)'), (N'SELECT FORMAT(5, ''N'', 1)'), (N'SELECT FORMAT(5, ''N'', '''')'), (N'SELECT FORMAT(5, ''N'', NULL)'), (N'SELECT FORMAT(5)');
                    DECLARE @i INT = 1, @s NVARCHAR(400); DECLARE @r TABLE (Id INT, N INT, V INT, T INT, M NVARCHAR(300));
                    WHILE @i <= (SELECT MAX(Id) FROM @q) BEGIN SELECT @s = Q FROM @q WHERE Id = @i; BEGIN TRY EXEC (@s) END TRY BEGIN CATCH INSERT @r VALUES (@i, ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE()) END CATCH; SET @i += 1 END;
                    SELECT * FROM @r ORDER BY Id;",
            expected_rows: vec![
                vec!["1", "8116", "16", "1", "Argument data type varchar is invalid for argument 1 of format function."],
                vec!["2", "8116", "16", "1", "Argument data type NULL is invalid for argument 2 of format function."],
                vec!["3", "8116", "16", "1", "Argument data type int is invalid for argument 2 of format function."],
                vec!["4", "8116", "16", "1", "Argument data type int is invalid for argument 3 of format function."],
                vec!["5", "9818", "16", "1", "The culture parameter '' provided in the function call is not supported."],
                vec!["6", "9818", "16", "1", "The culture parameter 'NULL' provided in the function call is not supported."],
                vec!["7", "189", "15", "1", "The format function requires 2 to 3 arguments."],
            ],
        },
    ]
}
