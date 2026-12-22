use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "datetime_dateadd_month_end_clamping_and_units",
            setup: "",
            query: "SELECT CAST(DATEADD(month, 1, CAST(N'2026-01-31' AS DATE)) AS NVARCHAR(20)) AS M1, CAST(DATEADD(year, 1, CAST(N'2024-02-29' AS DATE)) AS NVARCHAR(20)) AS Leap, CAST(DATEADD(quarter, 1, CAST(N'2026-01-15' AS DATE)) AS NVARCHAR(20)) AS Q1, CAST(DATEADD(day, -5, CAST(N'2026-03-02' AS DATE)) AS NVARCHAR(20)) AS DPrev;",
            expected_rows: vec![vec!["2026-02-28", "2025-02-28", "2026-04-15", "2026-02-25"]],
        },
        Scenario {
            name: "datetime_datediff_calendar_boundaries",
            setup: "",
            query: "SELECT DATEDIFF(year, CAST(N'2025-12-31' AS DATE), CAST(N'2026-01-01' AS DATE)) AS YrDiff, DATEDIFF(month, CAST(N'2026-01-31' AS DATE), CAST(N'2026-02-01' AS DATE)) AS MoDiff, DATEDIFF(day, CAST(N'2026-01-01' AS DATE), CAST(N'2026-01-10' AS DATE)) AS DyDiff, DATEDIFF(hour, CAST(N'2026-01-01 23:59:00' AS DATETIME2(0)), CAST(N'2026-01-02 00:01:00' AS DATETIME2(0))) AS HrDiff;",
            expected_rows: vec![vec!["1", "1", "9", "1"]],
        },
        Scenario {
            name: "datetime_datepart_datename_ymd",
            setup: "",
            query: "SELECT YEAR(CAST(N'2026-02-10' AS DATE)) AS Y, MONTH(CAST(N'2026-02-10' AS DATE)) AS M, DAY(CAST(N'2026-02-10' AS DATE)) AS D, DATEPART(quarter, CAST(N'2026-08-10' AS DATE)) AS Q, DATEPART(dayofyear, CAST(N'2026-02-01' AS DATE)) AS Doy, DATEPART(weekday, CAST(N'2026-01-04' AS DATE)) AS WdSun, DATENAME(month, CAST(N'2026-02-10' AS DATE)) AS MName;",
            expected_rows: vec![vec!["2026", "2", "10", "3", "32", "1", "February"]],
        },
        Scenario {
            name: "datetime_fromparts",
            setup: "",
            query: "SELECT CAST(DATEFROMPARTS(2026, 2, 10) AS NVARCHAR(20)) AS Df, CAST(TIMEFROMPARTS(14, 5, 9, 0, 0) AS NVARCHAR(20)) AS Tf, CAST(DATETIME2FROMPARTS(2026, 2, 10, 14, 5, 9, 0, 0) AS NVARCHAR(30)) AS Dt2;",
            expected_rows: vec![vec!["2026-02-10", "14:05:09", "2026-02-10 14:05:09"]],
        },
        Scenario {
            name: "datetime_eomonth_offset_and_datetrunc",
            setup: "",
            query: "SELECT CAST(EOMONTH(CAST(N'2026-01-15' AS DATE), 1) AS NVARCHAR(20)) AS EoNext, CAST(DATETRUNC(month, CAST(N'2026-02-17' AS DATE)) AS NVARCHAR(20)) AS TrMo, CAST(DATETRUNC(year, CAST(N'2026-02-17' AS DATE)) AS NVARCHAR(20)) AS TrYr;",
            expected_rows: vec![vec!["2026-02-28", "2026-02-01", "2026-01-01"]],
        },
        Scenario {
            name: "datetime_isdate",
            setup: "",
            query: "SELECT ISDATE(N'2026-02-28') AS Ok, ISDATE(N'2026-02-30') AS BadDay, ISDATE(N'not-a-date') AS BadStr;",
            expected_rows: vec![vec!["1", "0", "0"]],
        },
        Scenario {
            name: "datetime_convert_styles",
            setup: "",
            query: "SELECT CONVERT(VARCHAR(10), CAST(N'2026-02-05' AS DATE), 23) AS S23, CONVERT(VARCHAR(10), CAST(N'2026-02-05' AS DATE), 101) AS S101, CONVERT(VARCHAR(10), CAST(N'2026-02-05' AS DATE), 103) AS S103, CONVERT(VARCHAR(10), CAST(N'2026-02-05' AS DATE), 104) AS S104, CONVERT(VARCHAR(19), CAST(N'2026-02-05 09:04:03' AS DATETIME2(0)), 120) AS S120, CONVERT(VARCHAR(25), CAST(N'2026-02-05 09:04:03' AS DATETIME2(0)), 126) AS S126;",
            expected_rows: vec![vec![
                "2026-02-05",
                "02/05/2026",
                "05/02/2026",
                "05.02.2026",
                "2026-02-05 09:04:03",
                "2026-02-05T09:04:03",
            ]],
        },
        Scenario {
            name: "text_becomes_a_date_by_the_rule_of_its_target",
            setup: "CREATE TABLE DtT (Id INT IDENTITY, D DATETIME NULL, S SMALLDATETIME NULL, D2 DATETIME2 NULL);",
            query: "BEGIN TRY INSERT DtT (D) VALUES ('2024-01-05T10:00:00.1234567') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; BEGIN TRY INSERT DtT (S) VALUES ('2024-01-05T10:00:00.1234567') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    INSERT DtT (D2) VALUES ('2024-01-05T10:00:00.1234567'); INSERT DtT (D) SELECT D2 FROM DtT; BEGIN TRY SELECT COUNT(*) FROM DtT WHERE D >= '2024-01-05T10:00:00+02:00' END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH;
                    BEGIN TRY SELECT DATEADD(DAY, 1, '2024-01-05T10:00') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; SELECT CONVERT(VARCHAR(30), D, 121), CONVERT(VARCHAR(30), D2, 121) FROM DtT;
                    SELECT ISDATE('2024-01-05T10:00:00.123'), ISDATE('2024-01-05T10:00:00.1234'), ISDATE('2024-01-05 10:00:00Z'), ISDATE('2024-01-05 10AM');
                    SELECT CONVERT(VARCHAR(20), TRY_CAST('2024-01-05T10:00:60' AS DATETIME2), 120), CONVERT(VARCHAR(20), TRY_CAST('2024-01-05 10 PM' AS DATETIME), 120), CONVERT(VARCHAR(20), TRY_CAST('13:00PM' AS TIME), 108);
                    SELECT CONVERT(VARCHAR(40), SWITCHOFFSET('2024-01-05T10:00:00.1234567', '+01:00'), 121);",
            expected_rows: vec![
                vec!["241"],
                vec!["295"],
                vec!["241"],
                vec!["241"],
                vec!["NULL", "2024-01-05 10:00:00.1234567"],
                vec!["2024-01-05 10:00:00.123", "NULL"],
                vec!["1", "0", "0", "1"],
                vec!["NULL", "2024-01-05 22:00:00", "13:00:00"],
                vec!["2024-01-05 11:00:00.1234567 +01:00"],
            ],
        },
        Scenario {
            name: "convert_style_sets_the_order_of_a_numeric_date",
            setup: "",
            query: "SELECT CONVERT(VARCHAR(8), CONVERT(DATE, '05.01.2024', 103), 112), CONVERT(VARCHAR(8), CONVERT(DATETIME, '05/01/2024', 104), 112), CONVERT(VARCHAR(8), CONVERT(DATETIME2, '05-01-2024 10:00', 105), 112), CONVERT(VARCHAR(8), CONVERT(DATE, '05.01.2024', 101), 112);
                    SELECT CONVERT(VARCHAR(8), TRY_CONVERT(DATE, '2024-01-05', 103), 112), CONVERT(VARCHAR(8), TRY_CONVERT(DATETIME, '2024-01-05', 103), 112), CONVERT(VARCHAR(8), TRY_CONVERT(DATE, '05/01/2024', 120), 112), CONVERT(VARCHAR(8), TRY_CONVERT(DATETIME, '05/01/2024', 120), 112), CONVERT(VARCHAR(8), TRY_CONVERT(DATE, '05/01/2024', 1), 112), CONVERT(VARCHAR(8), TRY_CONVERT(DATE, '05/01/24', 3), 112), CONVERT(VARCHAR(8), TRY_CONVERT(DATE, '05/01/24', 103), 112);
                    SET DATEFORMAT dmy; SELECT CONVERT(VARCHAR(8), CONVERT(DATETIME, '2024-01-05'), 112), CONVERT(VARCHAR(8), CONVERT(DATETIME2, '2024-01-05'), 112), CONVERT(VARCHAR(8), CONVERT(DATETIME, '2024-01-05T10:00:00'), 112), CONVERT(VARCHAR(8), CONVERT(DATETIME, '05/01/2024', 101), 112);",
            expected_rows: vec![
                vec!["20240105", "20240105", "20240105", "20240501"],
                vec!["NULL", "20240501", "NULL", "20240501", "NULL", "20240105", "NULL"],
                vec!["20240501", "20240105", "20240105", "20240501"],
            ],
        },
    ]
}
