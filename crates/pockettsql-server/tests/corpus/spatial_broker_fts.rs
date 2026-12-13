use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "spatial_geometry_methods_and_index",
            setup: "CREATE TABLE dbo.GeoShapes (Id INT PRIMARY KEY, Shape GEOMETRY NOT NULL);\nGO\nINSERT INTO dbo.GeoShapes VALUES (1, geometry::STGeomFromText('POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))', 0)), (2, geometry::STPointFromText('POINT(3 4)', 0));",
            query: "DECLARE @p1 GEOMETRY = geometry::STPointFromText('POINT(0 0)', 0);
                DECLARE @p2 GEOMETRY = geometry::STPointFromText('POINT(3 4)', 0);
                SELECT
                    CAST(ROUND(@p1.STDistance(@p2), 4) AS DECIMAL(10,4)) AS Dist,
                    CAST(@p2.STX AS INT) AS X,
                    CAST(@p2.STY AS INT) AS Y,
                    @p2.STSrid AS Srid;
                SELECT
                    CAST(ROUND(s.Shape.STArea(), 2) AS DECIMAL(10,2)) AS Area,
                    s.Shape.STContains(@p2) AS ContainsPt,
                    @p2.STWithin(s.Shape) AS PtWithin
                FROM dbo.GeoShapes s WHERE s.Id = 1;",
            expected_rows: vec![
                vec!["5.0000", "3", "4", "0"],
                vec!["100.00", "1", "1"],
            ],
        },
        Scenario {
            name: "spatial_geography_lat_long_distance",
            setup: "",
            query: "DECLARE @g1 GEOGRAPHY = geography::STPointFromText('POINT(-122.3490 47.6510)', 4326);
                DECLARE @g2 GEOGRAPHY = geography::STPointFromText('POINT(-122.3490 47.6510)', 4326);
                SELECT
                    CAST(ROUND(@g1.Lat, 4) AS DECIMAL(10,4)) AS Lat,
                    CAST(ROUND(@g1.Long, 4) AS DECIMAL(10,4)) AS Lon,
                    CAST(@g1.STDistance(@g2) AS INT) AS ZeroDist,
                    @g1.STSrid AS Srid;",
            expected_rows: vec![vec!["47.6510", "-122.3490", "0", "4326"]],
        },
        Scenario {
            name: "service_broker_dialog_send_receive_end",
            setup: "ALTER DATABASE CURRENT SET ENABLE_BROKER WITH ROLLBACK IMMEDIATE;\nGO\nCREATE MESSAGE TYPE [//Demo/Msg] VALIDATION = NONE;\nGO\nCREATE CONTRACT [//Demo/Contract] ([//Demo/Msg] SENT BY INITIATOR);\nGO\nCREATE QUEUE dbo.TargetQueue;\nGO\nCREATE QUEUE dbo.InitQueue;\nGO\nCREATE SERVICE [//Demo/TargetSvc] ON QUEUE dbo.TargetQueue ([//Demo/Contract]);\nGO\nCREATE SERVICE [//Demo/InitSvc] ON QUEUE dbo.InitQueue;",
            query: "DECLARE @h UNIQUEIDENTIFIER;
                BEGIN DIALOG CONVERSATION @h
                    FROM SERVICE [//Demo/InitSvc]
                    TO SERVICE N'//Demo/TargetSvc'
                    ON CONTRACT [//Demo/Contract]
                    WITH ENCRYPTION = OFF;
                SEND ON CONVERSATION @h MESSAGE TYPE [//Demo/Msg] (N'Hello Broker');
                RECEIVE TOP (1) message_type_name, CAST(message_body AS NVARCHAR(100)) AS body FROM dbo.TargetQueue;
                END CONVERSATION @h;",
            expected_rows: vec![vec!["//Demo/Msg", "Hello Broker"]],
        },
    ]
}
