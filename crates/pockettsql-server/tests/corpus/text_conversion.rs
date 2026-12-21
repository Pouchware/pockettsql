use super::Scenario;

/// The source type and the style select the text. The live oracle checks
/// every expected row below against SQL Server.
pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "text_default_styles_by_source_type",
            setup: "",
            query: "DECLARE @d datetime2(7) = '2024-02-09T13:45:12.3456789';
                SELECT CAST(CAST(@d AS datetime) AS varchar(40)), CAST(CAST(@d AS smalldatetime) AS varchar(40)),
                    CAST(@d AS varchar(40)), CAST(CAST(@d AS datetime2(0)) AS varchar(40)),
                    CAST(CAST(@d AS time(3)) AS varchar(40)), CAST(CAST(@d AS date) AS varchar(40));
                SELECT CONVERT(varchar(40), @d, 0), CONVERT(varchar(40), @d, 109), CONVERT(varchar(40), CAST(@d AS datetime), 113);",
            expected_rows: vec![
                vec!["Feb  9 2024  1:45PM", "Feb  9 2024  1:45PM", "2024-02-09 13:45:12.3456789",
                    "2024-02-09 13:45:12", "13:45:12.346", "2024-02-09"],
                vec!["Feb  9 2024  1:45PM", "Feb  9 2024  1:45:12.3456789PM", "09 Feb 2024 13:45:12:347"],
            ],
        },
        Scenario {
            name: "text_implicit_arguments_use_default_styles",
            setup: "",
            query: "DECLARE @d datetime = '2024-02-09T03:05:00', @f float = 1234567.891, @m money = 12.3456;
                SELECT CONCAT(@d, '|', @f, '|', @m), UPPER(@d), LEN(@f), REPLACE(@m, '.', ','), LEFT(@d, 6);
                DECLARE @s varchar(30); SET @s = @d; SELECT @s;",
            expected_rows: vec![
                vec!["Feb  9 2024  3:05AM|1.23457e+006|12.35", "FEB  9 2024  3:05AM", "12", "12,35", "Feb  9"],
                vec!["Feb  9 2024  3:05AM"],
            ],
        },
        Scenario {
            name: "text_float_and_money_styles",
            setup: "",
            query: "DECLARE @f float = 1234567.891, @m money = 1234567.8912;
                SELECT CONVERT(varchar(40), @f, 0), CONVERT(varchar(40), @f, 1), CONVERT(varchar(40), @f, 2), CONVERT(varchar(40), @f, 3);
                SELECT CONVERT(varchar(40), @m, 0), CONVERT(varchar(40), @m, 1), CONVERT(varchar(40), @m, 2);",
            expected_rows: vec![
                vec!["1.23457e+006", "1.2345679e+006", "1.234567891000000e+006", "1.2345678910000001e+006"],
                vec!["1234567.89", "1,234,567.89", "1234567.8912"],
            ],
        },
        Scenario {
            name: "text_insufficient_width_errors",
            setup: "",
            query: "SELECT CAST(12345 AS varchar(3)), CAST(CAST('2024-02-09' AS datetime) AS varchar(6));
                BEGIN TRY SELECT CAST(12345 AS nvarchar(3)); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;
                BEGIN TRY SELECT CAST(CAST(12.34 AS float) AS varchar(2)); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;
                BEGIN TRY SELECT CAST(CAST(12.34 AS money) AS varchar(2)); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_STATE(), ERROR_MESSAGE(); END CATCH;",
            expected_rows: vec![
                vec!["*", "Feb  9"],
                vec!["8115", "2", "Arithmetic overflow error converting expression to data type nvarchar."],
                vec!["232", "2", "Arithmetic overflow error for type varchar, value = 12.340000."],
                vec!["234", "2", "There is insufficient result space to convert a money value to varchar."],
            ],
        },
        Scenario {
            name: "text_string_addition_follows_type_precedence",
            setup: "",
            query: "SELECT '1' + 1.5, '1.55' + CAST(1.5 AS decimal(5,1)), CAST(CAST('2024-01-01' AS datetime) + '1:00' AS varchar(30)), LEN(REPLICATE('a', 8000) + 'b');
                SELECT CAST(0x01 AS varbinary(4)) + 0x02;",
            expected_rows: vec![
                vec!["2.5", "3.1", "Jan  1 2024  1:00AM", "8000"],
                vec!["0x0102"],
            ],
        },
        Scenario {
            name: "text_dateadd_keeps_the_source_type",
            setup: "",
            query: "SELECT CAST(DATEADD(day, 1, CAST('2024-01-01T10:00:00+02:00' AS datetimeoffset(3))) AS varchar(40)),
                    CAST(DATEADD(hour, 20, CAST('10:00' AS time(0))) AS varchar(40)),
                    CAST(DATEADD(second, 31, CAST('2024-01-01' AS smalldatetime)) AS varchar(40)),
                    CAST(DATEADD(nanosecond, 150, CAST('2024-01-01' AS datetime2)) AS varchar(40)),
                    CAST(TIMEFROMPARTS(1, 2, 3, 4, 3) AS varchar(40));
                SELECT CAST(SQL_VARIANT_PROPERTY(GETDATE(), 'BaseType') AS varchar(20)), CAST(SQL_VARIANT_PROPERTY(DATEADD(day, 1, '20240101'), 'BaseType') AS varchar(20));",
            expected_rows: vec![
                vec!["2024-01-02 10:00:00.000 +02:00", "06:00:00", "Jan  1 2024 12:01AM", "2024-01-01 00:00:00.0000002", "01:02:03.004"],
                vec!["datetime", "datetime"],
            ],
        },
        Scenario {
            name: "text_json_value_forms",
            setup: "",
            query: "SELECT (SELECT CAST(1.5 AS money) a, CAST(2.5 AS float) b, CAST('2024-02-09' AS datetime) c,
                    CAST('2024-02-09T10:20:30+00:00' AS datetimeoffset(0)) d, CAST('10:20:30' AS time) e FOR JSON PATH);",
            expected_rows: vec![vec![
                "[{\"a\":1.5000,\"b\":2.500000000000000e+000,\"c\":\"2024-02-09T00:00:00\",\"d\":\"2024-02-09T10:20:30Z\",\"e\":\"10:20:30\"}]",
            ]],
        },
        Scenario {
            name: "xml_path_concatenation_escapes_and_names",
            setup: "CREATE TABLE dbo.X(g int, s varchar(20));\nGO\nINSERT dbo.X VALUES(1,'a<b'),(1,'c&d'),(1,'c&d'),(2,'e');",
            query: "SELECT g, STUFF((SELECT ',' + s FROM dbo.X i WHERE i.g = o.g ORDER BY s FOR XML PATH('')), 1, 1, ''),
                    STUFF((SELECT DISTINCT ',' + s FROM dbo.X i WHERE i.g = o.g FOR XML PATH(''), TYPE).value('.', 'varchar(max)'), 1, 1, ''),
                    (SELECT TOP 1 s FROM dbo.X i WHERE i.g = o.g ORDER BY s FOR XML PATH(''))
                FROM dbo.X o GROUP BY g ORDER BY g;",
            expected_rows: vec![
                vec!["1", "a&lt;b,c&amp;d,c&amp;d", "a<b,c&d", "<s>a&lt;b</s>"],
                vec!["2", "e", "e", "<s>e</s>"],
            ],
        },
        Scenario {
            name: "xml_node_tests_nesting_and_value_forms",
            setup: "",
            query: "SELECT (SELECT 'z' AS [@id], 'b' AS [text()], 1 AS [a/b], 2 AS [a/c], (SELECT 1 AS k FOR XML PATH('in'), TYPE) FOR XML PATH('w')),
                    (SELECT v AS [data()] FROM (VALUES('p'), ('q')) t(v) FOR XML PATH('')),
                    (SELECT CAST(1.5 AS money) AS [m 1], CAST(2.5 AS float) AS f, CAST('2024-02-09' AS datetime) AS d FOR XML RAW),
                    (SELECT 1 AS a WHERE 1 = 0 FOR XML PATH);",
            expected_rows: vec![vec![
                "<w id=\"z\">b<a><b>1</b><c>2</c></a><in><k>1</k></in></w>",
                "p q",
                "<row m_x0020_1=\"1.5000\" f=\"2.500000000000000e+000\" d=\"2024-02-09T00:00:00\"/>",
                "NULL",
            ]],
        },
    ]
}
