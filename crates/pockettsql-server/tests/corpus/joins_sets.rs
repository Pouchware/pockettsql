use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "a_row_source_can_have_columns_that_nothing_reads",
            setup: "CREATE TABLE dbo.UnA (id INT, name VARCHAR(9)); INSERT dbo.UnA VALUES (1, 'x'), (2, 'y');
                    CREATE TABLE dbo.UnB (id INT, a INT, d DATE, n NVARCHAR(MAX)); INSERT dbo.UnB VALUES (7, 1, '20240101', N'q');
                    EXEC('CREATE FUNCTION dbo.UnF(@a INT, @s VARCHAR(9)) RETURNS TABLE AS RETURN SELECT 1 AS a, 2 AS b')",
            query: "SELECT a.name, x.id FROM dbo.UnA a OUTER APPLY (SELECT TOP 1 * FROM dbo.UnB b WHERE b.a = a.id ORDER BY b.d DESC) x ORDER BY a.id;
                    SELECT a FROM OPENJSON('[{\"a\":1,\"b\":\"x\",\"c\":2}]') WITH (a INT, b VARCHAR(5), c INT);
                    SELECT COUNT(*) FROM OPENJSON('[{\"a\":1,\"b\":\"x\"}]') WITH (a INT, b VARCHAR(5));
                    SELECT f.a FROM (VALUES (1)) t (x) CROSS APPLY dbo.UnF(t.x, 'q') f;
                    UPDATE a SET id = x.a FROM dbo.UnA a CROSS APPLY (SELECT a.id + 10 AS a, 5 AS b, 'x' AS c) x; SELECT id FROM dbo.UnA ORDER BY id;
                    DELETE a FROM dbo.UnA a CROSS APPLY (SELECT a.id + 1 AS a, 'x' AS c) x WHERE x.a = 12; SELECT id FROM dbo.UnA",
            expected_rows: vec![
                vec!["x", "7"], vec!["y", "NULL"], vec!["1"], vec!["1"], vec!["1"], vec!["11"], vec!["12"], vec!["12"],
            ],
        },
        Scenario {
            name: "identity_insert_on_needs_the_identity_value",
            setup: "CREATE TABLE dbo.IdOn (id INT IDENTITY, a INT)",
            query: "SET IDENTITY_INSERT dbo.IdOn ON;
                    BEGIN TRY INSERT dbo.IdOn (a) VALUES (1) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY INSERT dbo.IdOn DEFAULT VALUES END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    INSERT dbo.IdOn (id, a) VALUES (5, 2);
                    SET IDENTITY_INSERT dbo.IdOn OFF;
                    INSERT dbo.IdOn (a) VALUES (3); SELECT id, a FROM dbo.IdOn ORDER BY id",
            expected_rows: vec![vec!["545"], vec!["545"], vec!["5", "2"], vec!["6", "3"]],
        },
        Scenario {
            name: "sets_compare_after_coercion",
            setup: "",
            query: "SELECT COUNT(*) FROM (SELECT '01' AS k UNION SELECT 1) u; SELECT COUNT(*) FROM (SELECT 1 AS k INTERSECT SELECT '01') u; SELECT COUNT(*) FROM (SELECT 1 AS k EXCEPT SELECT '01') u; SELECT COUNT(*) FROM (SELECT 1.00 AS v UNION SELECT 1.0) d; SELECT COUNT(*) FROM (SELECT 'a' AS k UNION SELECT 'A') u",
            expected_rows: vec![vec!["1"],vec!["1"],vec!["0"],vec!["1"],vec!["1"]],
        },
        Scenario {
            name: "sets_per_operand_top",
            setup: "",
            query: "SELECT COUNT(*) FROM (SELECT TOP(1) x FROM (VALUES (1),(2)) a(x) UNION ALL SELECT 3) u; SELECT COUNT(*) FROM (SELECT TOP(50) PERCENT x FROM (VALUES (1),(2),(3)) a(x) UNION ALL SELECT 4) u",
            expected_rows: vec![vec!["2"],vec!["3"]],
        },
        Scenario {
            name: "sets_values_type_order",
            setup: "",
            query: "SELECT v, DATALENGTH(v) FROM (VALUES (CAST(1 AS tinyint)), (300)) x(v) ORDER BY v; SELECT SUM(v) FROM (VALUES (1)) a(x) CROSS APPLY (VALUES (CAST(1 AS TINYINT)),(300)) b(v); SELECT SUM(v) FROM (VALUES ('01'), (2), (NULL)) a(v)",
            expected_rows: vec![vec!["1","4"],vec!["300","4"],vec!["301"],vec!["3"]],
        },
        Scenario {
            name: "joins_group_null_keys",
            setup: "CREATE TABLE G(v INT NULL); INSERT G VALUES(NULL),(1),(NULL),(1);",
            query: "SELECT v, COUNT(*), COUNT(v), SUM(v), AVG(v) FROM G GROUP BY v ORDER BY v; SELECT COUNT(*) FROM G a JOIN G b ON a.v=b.v; SELECT COUNT(*) FROM G a LEFT JOIN G b ON a.v=b.v;",
            expected_rows: vec![vec!["NULL", "2", "0", "NULL", "NULL"], vec!["1", "2", "2", "2", "1"], vec!["4"], vec!["6"]],
        },
        Scenario {
            name: "joins_inner_left_right_full_cross",
            setup: "CREATE TABLE JA (Id INT PRIMARY KEY, Name NVARCHAR(10)); CREATE TABLE JB (Id INT PRIMARY KEY, Val INT); INSERT INTO JA VALUES (1, N'a'), (2, N'b'); INSERT INTO JB VALUES (2, 20), (3, 30);",
            query: "SELECT COALESCE(a.Id, -1) AS AId, COALESCE(b.Id, -1) AS BId FROM JA a FULL OUTER JOIN JB b ON a.Id = b.Id ORDER BY AId, BId; SELECT a.Id, b.Id FROM JA a RIGHT JOIN JB b ON a.Id = b.Id ORDER BY b.Id; SELECT COUNT(*) FROM JA CROSS JOIN JB;",
            expected_rows: vec![
                vec!["-1", "3"],
                vec!["1", "-1"],
                vec!["2", "2"],
                vec!["2", "2"],
                vec!["NULL", "3"],
                vec!["4"],
            ],
        },
        Scenario {
            name: "joins_self_join_and_multi_table",
            setup: "CREATE TABLE Emp (Id INT PRIMARY KEY, Name NVARCHAR(10), MgrId INT NULL); INSERT INTO Emp VALUES (1, N'CEO', NULL), (2, N'VP', 1), (3, N'Dev', 2);",
            query: "SELECT e.Name AS Emp, m.Name AS Mgr FROM Emp e LEFT JOIN Emp m ON e.MgrId = m.Id ORDER BY e.Id;",
            expected_rows: vec![
                vec!["CEO", "NULL"],
                vec!["VP", "CEO"],
                vec!["Dev", "VP"],
            ],
        },
        Scenario {
            name: "sets_union_intersect_except_and_offset",
            setup: "",
            query: "SELECT v FROM (VALUES (1), (2), (2), (3)) a(v) UNION SELECT v FROM (VALUES (2), (4)) b(v) ORDER BY v; SELECT v FROM (VALUES (1), (2), (3)) a(v) INTERSECT SELECT v FROM (VALUES (2), (3), (4)) b(v) ORDER BY v; SELECT v FROM (VALUES (1), (2), (3)) a(v) EXCEPT SELECT v FROM (VALUES (2)) b(v) ORDER BY v;",
            expected_rows: vec![
                vec!["1"],
                vec!["2"],
                vec!["3"],
                vec!["4"],
                vec!["2"],
                vec!["3"],
                vec!["1"],
                vec!["3"],
            ],
        },
        Scenario {
            name: "subquery_correlated_scalar_and_exists",
            setup: "CREATE TABLE Depts (Id INT PRIMARY KEY, Name NVARCHAR(10)); CREATE TABLE Staff (Id INT PRIMARY KEY, DeptId INT, Sal INT); INSERT INTO Depts VALUES (1, N'Eng'), (2, N'Sales'), (3, N'Empty'); INSERT INTO Staff VALUES (1, 1, 100), (2, 1, 200), (3, 2, 150);",
            query: "SELECT d.Name, (SELECT MAX(s.Sal) FROM Staff s WHERE s.DeptId = d.Id) AS TopSal FROM Depts d WHERE EXISTS (SELECT 1 FROM Staff s WHERE s.DeptId = d.Id) ORDER BY d.Id;",
            expected_rows: vec![vec!["Eng", "200"], vec!["Sales", "150"]],
        },
        Scenario {
            name: "joins_derived_table_and_values_vtab",
            setup: "",
            query: "SELECT d.Id, COALESCE(v.Lbl, N'none') AS Lbl FROM (VALUES (1), (2), (3)) d(Id) LEFT JOIN (VALUES (1, N'x'), (3, N'z')) v(Id, Lbl) ON d.Id = v.Id ORDER BY d.Id;",
            expected_rows: vec![vec!["1", "x"], vec!["2", "none"], vec!["3", "z"]],
        },
        Scenario {
            name: "apply_cross_and_outer_top_n_per_group",
            setup: "CREATE TABLE Cust (Id INT PRIMARY KEY, Name NVARCHAR(10)); CREATE TABLE Ord (Id INT PRIMARY KEY, CustId INT, Amt INT); INSERT INTO Cust VALUES (1, N'Ali'), (2, N'Veli'); INSERT INTO Ord VALUES (10, 1, 50), (11, 1, 90);",
            query: "SELECT c.Name, o.Amt FROM Cust c OUTER APPLY (SELECT TOP 1 Amt FROM Ord o WHERE o.CustId = c.Id ORDER BY o.Amt DESC) o ORDER BY c.Id; SELECT c.Name, o.Amt FROM Cust c CROSS APPLY (SELECT TOP 1 Amt FROM Ord o WHERE o.CustId = c.Id ORDER BY o.Amt DESC) o ORDER BY c.Id;",
            expected_rows: vec![
                vec!["Ali", "90"],
                vec!["Veli", "NULL"],
                vec!["Ali", "90"],
            ],
        },
        Scenario {
            name: "joins_nested_and_parenthesised",
            setup: "CREATE TABLE NA(Id int PRIMARY KEY, a int); INSERT NA VALUES(1,1),(2,2),(3,3); CREATE TABLE NB(Id int, b int); INSERT NB VALUES(1,10),(2,20); CREATE TABLE NC(Id int, c int); INSERT NC VALUES(2,200);",
            query: "SELECT x.Id, y.b, z.c FROM NA x LEFT JOIN (NB y JOIN NC z ON z.Id=y.Id) ON y.Id=x.Id ORDER BY x.Id; SELECT x.Id, y.b, z.c FROM NA x LEFT JOIN NB y JOIN NC z ON z.Id=y.Id ON y.Id=x.Id ORDER BY x.Id; SELECT x.Id, y.b, z.c FROM (NA x JOIN NB y ON y.Id=x.Id) LEFT JOIN NC z ON z.Id=y.Id ORDER BY x.Id; SELECT x.a, y.b, z.c FROM NA x FULL JOIN (NB y RIGHT JOIN NC z ON z.Id=y.Id) ON y.Id=x.Id ORDER BY x.a; SELECT * FROM ((SELECT 1 a) p CROSS JOIN (VALUES(5)) v(b)); SELECT * FROM ((SELECT 1 a) UNION ALL (SELECT 2)) q ORDER BY a;",
            expected_rows: vec![
                vec!["1", "NULL", "NULL"],
                vec!["2", "20", "200"],
                vec!["3", "NULL", "NULL"],
                vec!["1", "NULL", "NULL"],
                vec!["2", "20", "200"],
                vec!["3", "NULL", "NULL"],
                vec!["1", "10", "NULL"],
                vec!["2", "20", "200"],
                vec!["1", "NULL", "NULL"],
                vec!["2", "20", "200"],
                vec!["3", "NULL", "NULL"],
                vec!["1", "5"],
                vec!["1"],
                vec!["2"],
            ],
        },
        Scenario {
            name: "writes_to_a_table_inside_a_nested_join",
            setup: "CREATE TABLE NA(Id int PRIMARY KEY, a int); INSERT NA VALUES(1,1),(2,2),(3,3); CREATE TABLE NB(Id int, b int); INSERT NB VALUES(1,10),(2,20);",
            query: "UPDATE y SET b=b+x.a OUTPUT inserted.b, w.a FROM NA x LEFT JOIN (NB y JOIN NA w ON w.Id=y.Id) ON y.Id=x.Id WHERE x.Id>1; SELECT @@ROWCOUNT; UPDATE x SET a=ISNULL(y.b,0) FROM NA x LEFT JOIN (NB y JOIN NA w ON w.Id=y.Id) ON y.Id=x.Id; SELECT Id, a FROM NA ORDER BY Id; DELETE y FROM NA x JOIN (NB y JOIN NA w ON w.Id=y.Id) ON y.Id=x.Id WHERE x.Id=1; SELECT Id, b FROM NB;",
            expected_rows: vec![
                vec!["22", "2"],
                vec!["1"],
                vec!["1", "10"],
                vec!["2", "22"],
                vec!["3", "0"],
                vec!["2", "22"],
            ],
        },
    ]
}
