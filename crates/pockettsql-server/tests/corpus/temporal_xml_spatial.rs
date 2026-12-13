use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "temporal_system_versioning_insert_update_delete",
            setup: "CREATE TABLE EmpHist (
                        Id INT PRIMARY KEY,
                        Salary INT NOT NULL,
                        SysStart DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                        SysEnd DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                        PERIOD FOR SYSTEM_TIME (SysStart, SysEnd)
                    ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.EmpHistArchive));
                    GO
                    INSERT INTO EmpHist (Id, Salary) VALUES (1, 1000), (2, 2000);
                    UPDATE EmpHist SET Salary = 1500 WHERE Id = 1;
                    DELETE FROM EmpHist WHERE Id = 2;",
            query: "SELECT COUNT(*) FROM EmpHist;
                    SELECT COUNT(*) FROM EmpHist FOR SYSTEM_TIME ALL WHERE Id = 1;
                    SELECT COUNT(*) FROM EmpHist FOR SYSTEM_TIME ALL WHERE Id = 2;",
            expected_rows: vec![vec!["1"], vec!["2"], vec!["1"]],
        },
        Scenario {
            name: "temporal_for_system_time_as_of_future_past",
            setup: "CREATE TABLE ProdPrice (
                        Id INT PRIMARY KEY,
                        Price INT NOT NULL,
                        ValidFrom DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                        ValidTo DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                        PERIOD FOR SYSTEM_TIME (ValidFrom, ValidTo)
                    ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.ProdPriceHist));
                    GO
                    INSERT INTO ProdPrice (Id, Price) VALUES (1, 50);",
            query: "SELECT COUNT(*) FROM ProdPrice FOR SYSTEM_TIME AS OF '2099-01-01 00:00:00';
                    SELECT COUNT(*) FROM ProdPrice FOR SYSTEM_TIME AS OF '2000-01-01 00:00:00';",
            expected_rows: vec![vec!["1"], vec!["0"]],
        },
        Scenario {
            name: "temporal_for_system_time_between_and_from_to",
            setup: "CREATE TABLE LedgerItem (
                        Id INT PRIMARY KEY,
                        Amt INT NOT NULL,
                        S DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                        E DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                        PERIOD FOR SYSTEM_TIME (S, E)
                    ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.LedgerItemHist));
                    GO
                    INSERT INTO LedgerItem (Id, Amt) VALUES (1, 10);
                    WAITFOR DELAY '00:00:00.020';
                    UPDATE LedgerItem SET Amt = 20 WHERE Id = 1;",
            query: "SELECT COUNT(*) FROM LedgerItem FOR SYSTEM_TIME BETWEEN '2000-01-01' AND '2099-01-01';
                    SELECT COUNT(*) FROM LedgerItem FOR SYSTEM_TIME FROM '2000-01-01' TO '2099-01-01';
                    SELECT COUNT(*) FROM LedgerItem FOR SYSTEM_TIME CONTAINED IN ('2000-01-01', '2099-01-01');",
            expected_rows: vec![vec!["2"], vec!["2"], vec!["1"]],
        },
        Scenario {
            name: "temporal_alter_system_versioning_off_and_on",
            setup: "CREATE TABLE ToggleTemp (
                        Id INT PRIMARY KEY,
                        Val NVARCHAR(20) NOT NULL,
                        SysStart DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                        SysEnd DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                        PERIOD FOR SYSTEM_TIME (SysStart, SysEnd)
                    ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.ToggleTempHist));
                    GO
                    INSERT INTO ToggleTemp (Id, Val) VALUES (1, N'A');
                    ALTER TABLE ToggleTemp SET (SYSTEM_VERSIONING = OFF);
                    INSERT INTO ToggleTemp (Id, Val) VALUES (2, N'B');
                    ALTER TABLE ToggleTemp SET (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.ToggleTempHist));
                    UPDATE ToggleTemp SET Val = N'B2' WHERE Id = 2;",
            query: "SELECT COUNT(*) FROM ToggleTemp;
                    SELECT COUNT(*) FROM dbo.ToggleTempHist;",
            expected_rows: vec![vec!["2"], vec!["1"]],
        },
        Scenario {
            name: "xml_modify_var_insert_into",
            setup: "",
            query: "DECLARE @x XML = N'<root><a/></root>';
                    SET @x.modify('insert <b id=\"2\">hi</b> into (/root)[1]');
                    SELECT @x.value('(/root/b/@id)[1]', 'INT'), @x.value('(/root/b)[1]', 'NVARCHAR(10)')",
            expected_rows: vec![vec!["2", "hi"]],
        },
        Scenario {
            name: "xml_modify_var_insert_as_first_and_last",
            setup: "",
            query: "DECLARE @x XML = N'<list><item>mid</item></list>';
                    SET @x.modify('insert <item>first</item> as first into (/list)[1]');
                    SET @x.modify('insert <item>last</item> as last into (/list)[1]');
                    SELECT @x.value('(/list/item)[1]', 'NVARCHAR(10)'), @x.value('(/list/item)[3]', 'NVARCHAR(10)')",
            expected_rows: vec![vec!["first", "last"]],
        },
        Scenario {
            name: "xml_modify_var_insert_before_after",
            setup: "",
            query: "DECLARE @x XML = N'<doc><mid/></doc>';
                    SET @x.modify('insert <before/> before (/doc/mid)[1]');
                    SET @x.modify('insert <after/> after (/doc/mid)[1]');
                    SELECT @x.value('local-name((/doc/*)[1])', 'NVARCHAR(10)'),
                           @x.value('local-name((/doc/*)[3])', 'NVARCHAR(10)')",
            expected_rows: vec![vec!["before", "after"]],
        },
        Scenario {
            name: "xml_modify_var_replace_value_text_and_attr",
            setup: "",
            query: "DECLARE @x XML = N'<cfg env=\"dev\"><port>80</port></cfg>';
                    SET @x.modify('replace value of (/cfg/@env)[1] with \"prod\"');
                    SET @x.modify('replace value of (/cfg/port/text())[1] with \"443\"');
                    SELECT @x.value('(/cfg/@env)[1]', 'NVARCHAR(10)'), @x.value('(/cfg/port)[1]', 'INT')",
            expected_rows: vec![vec!["prod", "443"]],
        },
        Scenario {
            name: "xml_modify_var_delete_element_and_attr",
            setup: "",
            query: "DECLARE @x XML = N'<root k=\"1\"><keep>ok</keep><drop>bye</drop></root>';
                    SET @x.modify('delete (/root/drop)[1]');
                    SET @x.modify('delete (/root/@k)[1]');
                    SELECT @x.exist('/root/drop'), @x.exist('/root/@k'), @x.value('(/root/keep)[1]', 'NVARCHAR(10)')",
            expected_rows: vec![vec!["0", "0", "ok"]],
        },
        Scenario {
            name: "xml_modify_var_sql_variable",
            setup: "",
            query: "DECLARE @x XML = N'<cfg><host>old</host></cfg>';
                    DECLARE @newHost NVARCHAR(20) = N'api.local';
                    SET @x.modify('replace value of (/cfg/host/text())[1] with sql:variable(\"@newHost\")');
                    SELECT @x.value('(/cfg/host)[1]', 'NVARCHAR(20)')",
            expected_rows: vec![vec!["api.local"]],
        },
        Scenario {
            name: "xml_modify_table_column_update",
            setup: "CREATE TABLE XmlDocs (Id INT PRIMARY KEY, Payload XML NOT NULL);
                    INSERT INTO XmlDocs VALUES
                        (1, N'<order status=\"new\"><total>10</total></order>'),
                        (2, N'<order status=\"new\"><total>20</total></order>');",
            query: "UPDATE XmlDocs SET Payload.modify('replace value of (/order/@status)[1] with \"paid\"') WHERE Id = 1;
                    SELECT Id, Payload.value('(/order/@status)[1]', 'NVARCHAR(10)') FROM XmlDocs ORDER BY Id;",
            expected_rows: vec![vec!["1", "paid"], vec!["2", "new"]],
        },
        Scenario {
            name: "spatial_polygon_intersection_union",
            setup: "",
            query: "DECLARE @a GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 4 0, 4 4, 0 4, 0 0))', 0);
                    DECLARE @b GEOMETRY = geometry::STGeomFromText('POLYGON((2 2, 6 2, 6 6, 2 6, 2 2))', 0);
                    SELECT CAST(ROUND(@a.STIntersection(@b).STArea(), 0) AS INT),
                           CAST(ROUND(@a.STUnion(@b).STArea(), 0) AS INT)",
            expected_rows: vec![vec!["4", "28"]],
        },
        Scenario {
            name: "spatial_polygon_difference_symdifference",
            setup: "",
            query: "DECLARE @a GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 4 0, 4 4, 0 4, 0 0))', 0);
                    DECLARE @b GEOMETRY = geometry::STGeomFromText('POLYGON((2 0, 6 0, 6 4, 2 4, 2 0))', 0);
                    SELECT CAST(ROUND(@a.STDifference(@b).STArea(), 0) AS INT),
                           CAST(ROUND(@a.STSymDifference(@b).STArea(), 0) AS INT)",
            expected_rows: vec![vec!["8", "16"]],
        },
        Scenario {
            name: "spatial_predicates_equals_disjoint",
            setup: "",
            query: "DECLARE @p1 GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))', 0);
                    DECLARE @p2 GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))', 0);
                    DECLARE @p3 GEOMETRY = geometry::STGeomFromText('POLYGON((5 5, 6 5, 6 6, 5 6, 5 5))', 0);
                    SELECT @p1.STEquals(@p2), @p1.STDisjoint(@p3), @p1.STDisjoint(@p2)",
            expected_rows: vec![vec!["1", "1", "0"]],
        },
        Scenario {
            name: "spatial_predicates_touches_overlaps",
            setup: "",
            query: "DECLARE @a GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))', 0);
                    DECLARE @touch GEOMETRY = geometry::STGeomFromText('POLYGON((2 0, 4 0, 4 2, 2 2, 2 0))', 0);
                    DECLARE @ov GEOMETRY = geometry::STGeomFromText('POLYGON((1 1, 3 1, 3 3, 1 3, 1 1))', 0);
                    SELECT @a.STTouches(@touch), @a.STOverlaps(@touch), @a.STOverlaps(@ov)",
            expected_rows: vec![vec!["1", "0", "1"]],
        },
        Scenario {
            name: "spatial_predicates_crosses",
            setup: "",
            query: "DECLARE @l1 GEOMETRY = geometry::STGeomFromText('LINESTRING(0 1, 3 1)', 0);
                    DECLARE @l2 GEOMETRY = geometry::STGeomFromText('LINESTRING(1 0, 1 3)', 0);
                    DECLARE @l3 GEOMETRY = geometry::STGeomFromText('LINESTRING(0 5, 3 5)', 0);
                    SELECT @l1.STCrosses(@l2), @l1.STCrosses(@l3)",
            expected_rows: vec![vec!["1", "0"]],
        },
        Scenario {
            name: "spatial_linestring_start_end_closed_simple",
            setup: "",
            query: "DECLARE @open GEOMETRY = geometry::STGeomFromText('LINESTRING(0 0, 3 4)', 0);
                    DECLARE @closed GEOMETRY = geometry::STGeomFromText('LINESTRING(0 0, 2 0, 2 2, 0 0)', 0);
                    SELECT CAST(@open.STStartPoint().STX AS INT),
                           CAST(@open.STEndPoint().STY AS INT),
                           @open.STIsClosed(),
                           @closed.STIsClosed(),
                           @open.STIsSimple()",
            expected_rows: vec![vec!["0", "4", "0", "1", "1"]],
        },
        Scenario {
            name: "spatial_multipoint_numgeometries_geometryn",
            setup: "",
            query: "DECLARE @mp GEOMETRY = geometry::STGeomFromText('MULTIPOINT((1 2), (5 6), (9 10))', 0);
                    SELECT @mp.STNumGeometries(),
                           CAST(@mp.STGeometryN(2).STX AS INT),
                           CAST(@mp.STGeometryN(2).STY AS INT)",
            expected_rows: vec![vec!["3", "5", "6"]],
        },
        Scenario {
            name: "spatial_polygon_exterior_ring",
            setup: "",
            query: "DECLARE @poly GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 3 0, 3 4, 0 4, 0 0))', 0);
                    SELECT CAST(@poly.STExteriorRing().STLength() AS INT),
                           @poly.STExteriorRing().STIsClosed()",
            expected_rows: vec![vec!["14", "1"]],
        },
        Scenario {
            name: "spatial_within_contains_intersects",
            setup: "",
            query: "DECLARE @outer GEOMETRY = geometry::STGeomFromText('POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))', 0);
                    DECLARE @inner GEOMETRY = geometry::STGeomFromText('POINT(5 5)', 0);
                    SELECT @inner.STWithin(@outer), @outer.STContains(@inner), @outer.STIntersects(@inner)",
            expected_rows: vec![vec!["1", "1", "1"]],
        },
        Scenario {
            name: "spatial_geography_distance_roundtrip",
            setup: "",
            query: "DECLARE @g1 GEOGRAPHY = geography::STPointFromText('POINT(-122.34900 47.65100)', 4326);
                    DECLARE @g2 GEOGRAPHY = geography::STPointFromText('POINT(-122.34900 47.65100)', 4326);
                    SELECT CAST(@g1.STDistance(@g2) AS INT), @g1.STEquals(@g2)",
            expected_rows: vec![vec!["0", "1"]],
        },
        Scenario {
            name: "xml_nodes_and_cross_apply",
            setup: "",
            query: "DECLARE @x XML = N'<items><item id=\"10\">A</item><item id=\"20\">B</item></items>';
                    SELECT n.value('@id', 'INT') AS Id, n.value('.', 'NVARCHAR(10)') AS Name
                    FROM @x.nodes('/items/item') AS T(n)
                    ORDER BY Id;",
            expected_rows: vec![vec!["10", "A"], vec!["20", "B"]],
        },
    ]
}
