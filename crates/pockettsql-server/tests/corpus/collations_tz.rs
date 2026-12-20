use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "collation_turkish_case_mapping",
            setup: "",
            query: "SELECT UPPER(N'i' COLLATE Turkish_CI_AS), LOWER(N'I' COLLATE Turkish_CI_AS)",
            expected_rows: vec![vec!["İ", "ı"]],
        },
        Scenario {
            name: "collation_turkish_ci_as_i_dot",
            setup: "",
            query: "SELECT CASE WHEN N'istanbul' COLLATE Turkish_CI_AS = N'İSTANBUL' COLLATE Turkish_CI_AS THEN 1 ELSE 0 END,
                           CASE WHEN N'isparta' COLLATE Turkish_CI_AS = N'ISPARTA' COLLATE Turkish_CI_AS THEN 1 ELSE 0 END,
                           CASE WHEN N'ısparta' COLLATE Turkish_CI_AS = N'ISPARTA' COLLATE Turkish_CI_AS THEN 1 ELSE 0 END",
            expected_rows: vec![vec!["1", "0", "1"]],
        },
        Scenario {
            name: "collation_turkish_ci_as_column_eq",
            setup: "CREATE TABLE TrCities (Id INT PRIMARY KEY, Name NVARCHAR(50) COLLATE Turkish_CI_AS NOT NULL);
                    INSERT INTO TrCities VALUES (1, N'istanbul'), (2, N'ısparta'), (3, N'İzmir');",
            query: "SELECT COUNT(*) FROM TrCities WHERE Name = N'İSTANBUL';
                    SELECT COUNT(*) FROM TrCities WHERE Name = N'ISPARTA';",
            expected_rows: vec![vec!["1"], vec!["1"]],
        },
        Scenario {
            name: "collation_turkish_cs_as",
            setup: "",
            query: "SELECT CASE WHEN N'İSTANBUL' COLLATE Turkish_CS_AS = N'istanbul' COLLATE Turkish_CS_AS THEN 1 ELSE 0 END,
                           CASE WHEN N'İSTANBUL' COLLATE Turkish_CS_AS = N'İSTANBUL' COLLATE Turkish_CS_AS THEN 1 ELSE 0 END",
            expected_rows: vec![vec!["0", "1"]],
        },
        Scenario {
            name: "collation_cs_as_case_sensitive",
            setup: "CREATE TABLE CsItems (Id INT PRIMARY KEY, Code NVARCHAR(20) COLLATE SQL_Latin1_General_CP1_CS_AS NOT NULL);
                    INSERT INTO CsItems VALUES (1, N'Abc'), (2, N'abc'), (3, N'ABC');",
            query: "SELECT Id FROM CsItems WHERE Code = N'abc';",
            expected_rows: vec![vec!["2"]],
        },
        Scenario {
            name: "collation_bin2_exact_bytes",
            setup: "",
            query: "SELECT CASE WHEN N'abc' COLLATE Latin1_General_BIN2 = N'abc  ' COLLATE Latin1_General_BIN2 THEN 1 ELSE 0 END,
                           CASE WHEN N'abc' COLLATE Latin1_General_BIN2 = N'ABC' COLLATE Latin1_General_BIN2 THEN 1 ELSE 0 END,
                           CASE WHEN N'abc' COLLATE Latin1_General_BIN2 = N'abc' COLLATE Latin1_General_BIN2 THEN 1 ELSE 0 END",
            expected_rows: vec![vec!["1", "0", "1"]],
        },
        Scenario {
            name: "collation_ci_as_order_by_distinct",
            setup: "CREATE TABLE MixCase (Id INT PRIMARY KEY, Tag NVARCHAR(20));
                    INSERT INTO MixCase VALUES (1, N'alpha'), (2, N'ALPHA'), (3, N'Beta');",
            query: "SELECT COUNT(DISTINCT Tag COLLATE SQL_Latin1_General_CP1_CI_AS),
                           COUNT(DISTINCT Tag COLLATE SQL_Latin1_General_CP1_CS_AS)
                    FROM MixCase",
            expected_rows: vec![vec!["2", "3"]],
        },
        Scenario {
            name: "collation_turkish_in_list",
            setup: "CREATE TABLE TrWords (Id INT PRIMARY KEY, W NVARCHAR(30) COLLATE Turkish_CI_AS);
                    INSERT INTO TrWords VALUES (1, N'şeker'), (2, N'çay'), (3, N'elma');",
            query: "SELECT Id FROM TrWords WHERE W IN (N'ŞEKER', N'ARMUT') ORDER BY Id",
            expected_rows: vec![vec!["1"]],
        },
        Scenario {
            name: "collation_turkish_between",
            setup: "CREATE TABLE TrCodes (Id INT PRIMARY KEY, Code NVARCHAR(20) COLLATE Turkish_CI_AS);
                    INSERT INTO TrCodes VALUES (1, N'a'), (2, N'i'), (3, N'z');",
            query: "SELECT Id FROM TrCodes WHERE Code BETWEEN N'H' AND N'J' ORDER BY Id",
            expected_rows: vec![vec!["2"]],
        },
        Scenario {
            name: "dto_cast_and_convert_127",
            setup: "",
            query: "SELECT CONVERT(NVARCHAR(40), CAST('2026-06-15 10:30:00 +03:00' AS DATETIMEOFFSET(0)), 127),
                           DATEPART(TZOFFSET, CAST('2026-06-15 10:30:00 +03:00' AS DATETIMEOFFSET(0)))",
            expected_rows: vec![vec!["2026-06-15T07:30:00Z", "180"]],
        },
        Scenario {
            name: "dto_at_time_zone_turkey",
            setup: "",
            query: "SELECT CONVERT(NVARCHAR(40), CAST('2026-06-15 12:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Turkey Standard Time', 127),
                           DATEPART(TZOFFSET, CAST('2026-06-15 12:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Turkey Standard Time'),
                           CONVERT(NVARCHAR(19), CAST(CAST('2026-06-15 12:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Turkey Standard Time' AS DATETIME2(0)), 120)",
            expected_rows: vec![vec!["2026-06-15T12:00:00Z", "180", "2026-06-15 15:00:00"]],
        },
        Scenario {
            name: "dto_at_time_zone_utc_literal",
            setup: "",
            query: "SELECT CONVERT(NVARCHAR(40), CAST('2026-01-15 08:00:00' AS DATETIME2(0)) AT TIME ZONE 'UTC', 127)",
            expected_rows: vec![vec!["2026-01-15T08:00:00Z"]],
        },
        Scenario {
            name: "dto_at_time_zone_us_eastern_winter",
            setup: "",
            query: "SELECT CONVERT(NVARCHAR(40), CAST('2026-01-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Eastern Standard Time', 127),
                           DATEPART(TZOFFSET, CAST('2026-01-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Eastern Standard Time'),
                           CONVERT(NVARCHAR(19), CAST(CAST('2026-01-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Eastern Standard Time' AS DATETIME2(0)), 120)",
            expected_rows: vec![vec!["2026-01-15T17:00:00Z", "-300", "2026-01-15 12:00:00"]],
        },
        Scenario {
            name: "dto_at_time_zone_us_eastern_summer_dst",
            setup: "",
            query: "SELECT CONVERT(NVARCHAR(40), CAST('2026-07-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Eastern Standard Time', 127),
                           DATEPART(TZOFFSET, CAST('2026-07-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Eastern Standard Time'),
                           CONVERT(NVARCHAR(19), CAST(CAST('2026-07-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Eastern Standard Time' AS DATETIME2(0)), 120)",
            expected_rows: vec![vec!["2026-07-15T17:00:00Z", "-240", "2026-07-15 13:00:00"]],
        },
        Scenario {
            name: "dto_at_time_zone_pacific_winter_summer",
            setup: "",
            query: "SELECT DATEPART(TZOFFSET, CAST('2026-01-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Pacific Standard Time'),
                           DATEPART(TZOFFSET, CAST('2026-07-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Pacific Standard Time'),
                           CONVERT(NVARCHAR(19), CAST(CAST('2026-01-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Pacific Standard Time' AS DATETIME2(0)), 120),
                           CONVERT(NVARCHAR(19), CAST(CAST('2026-07-15 17:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'Pacific Standard Time' AS DATETIME2(0)), 120)",
            expected_rows: vec![vec!["-480", "-420", "2026-01-15 09:00:00", "2026-07-15 10:00:00"]],
        },
        Scenario {
            name: "dto_at_time_zone_london_bst_gmt",
            setup: "",
            query: "SELECT DATEPART(TZOFFSET, CAST('2026-01-15 12:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'GMT Standard Time'),
                           DATEPART(TZOFFSET, CAST('2026-07-15 12:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'GMT Standard Time'),
                           CONVERT(NVARCHAR(19), CAST(CAST('2026-07-15 12:00:00 +00:00' AS DATETIMEOFFSET(0)) AT TIME ZONE 'GMT Standard Time' AS DATETIME2(0)), 120)",
            expected_rows: vec![vec!["0", "60", "2026-07-15 13:00:00"]],
        },
        Scenario {
            name: "dto_switchoffset",
            setup: "",
            query: "SELECT DATEPART(TZOFFSET, SWITCHOFFSET(CAST('2026-05-01 12:00:00 +00:00' AS DATETIMEOFFSET(0)), '+02:00')),
                           CONVERT(NVARCHAR(19), CAST(SWITCHOFFSET(CAST('2026-05-01 12:00:00 +00:00' AS DATETIMEOFFSET(0)), '+02:00') AS DATETIME2(0)), 120),
                           DATEPART(TZOFFSET, SWITCHOFFSET(CAST('2026-05-01 12:00:00 +02:00' AS DATETIMEOFFSET(0)), '-05:00')),
                           CONVERT(NVARCHAR(19), CAST(SWITCHOFFSET(CAST('2026-05-01 12:00:00 +02:00' AS DATETIMEOFFSET(0)), '-05:00') AS DATETIME2(0)), 120)",
            expected_rows: vec![vec!["120", "2026-05-01 14:00:00", "-300", "2026-05-01 05:00:00"]],
        },
        Scenario {
            name: "dto_todatetimeoffset",
            setup: "",
            query: "SELECT DATEPART(TZOFFSET, TODATETIMEOFFSET(CAST('2026-05-01 14:30:00' AS DATETIME2(0)), '+03:00')),
                           CONVERT(NVARCHAR(40), TODATETIMEOFFSET(CAST('2026-05-01 14:30:00' AS DATETIME2(0)), '+03:00'), 127),
                           DATEPART(TZOFFSET, TODATETIMEOFFSET(CAST('2026-05-01 14:30:00' AS DATETIME2(0)), -300)),
                           CONVERT(NVARCHAR(40), TODATETIMEOFFSET(CAST('2026-05-01 14:30:00' AS DATETIME2(0)), -300), 127)",
            expected_rows: vec![vec!["180", "2026-05-01T11:30:00Z", "-300", "2026-05-01T19:30:00Z"]],
        },
        Scenario {
            name: "dto_datepart_tzoffset",
            setup: "",
            query: "SELECT DATEPART(TZOFFSET, CAST('2026-05-01 12:00:00 +03:00' AS DATETIMEOFFSET)),
                           DATEPART(TZOFFSET, CAST('2026-05-01 12:00:00 -04:30' AS DATETIMEOFFSET))",
            expected_rows: vec![vec!["180", "-270"]],
        },
        Scenario {
            name: "dto_table_storage_and_comparison",
            setup: "CREATE TABLE TzEvents (Id INT PRIMARY KEY, HappenedAt DATETIMEOFFSET(0) NOT NULL);
                    INSERT INTO TzEvents VALUES
                        (1, '2026-05-01 12:00:00 +03:00'),
                        (2, '2026-05-01 10:00:00 +00:00'),
                        (3, '2026-05-01 05:30:00 -04:00');",
            query: "SELECT Id FROM TzEvents ORDER BY HappenedAt ASC",
            expected_rows: vec![vec!["1"], vec!["3"], vec!["2"]],
        },
        Scenario {
            name: "dto_datediff_across_offsets",
            setup: "",
            query: "SELECT DATEDIFF(MINUTE,
                                    CAST('2026-05-01 12:00:00 +03:00' AS DATETIMEOFFSET),
                                    CAST('2026-05-01 10:00:00 +00:00' AS DATETIMEOFFSET))",
            expected_rows: vec![vec!["60"]],
        },
        Scenario {
            name: "dto_dateadd_preserves_offset",
            setup: "",
            query: "SELECT CONVERT(NVARCHAR(40), DATEADD(HOUR, 2, CAST('2026-05-01 10:00:00 +03:00' AS DATETIMEOFFSET(0))), 127),
                           DATEPART(TZOFFSET, DATEADD(HOUR, 2, CAST('2026-05-01 10:00:00 +03:00' AS DATETIMEOFFSET(0))))",
            expected_rows: vec![vec!["2026-05-01T09:00:00Z", "180"]],
        },
        Scenario {
            name: "sys_time_zone_info_view",
            setup: "",
            query: "SELECT current_utc_offset FROM sys.time_zone_info WHERE name = N'Turkey Standard Time';
                    SELECT COUNT(*) FROM sys.time_zone_info WHERE name IN (N'UTC', N'Eastern Standard Time', N'Pacific Standard Time', N'Tokyo Standard Time');",
            expected_rows: vec![vec!["+03:00"], vec!["4"]],
        },
    ]
}
