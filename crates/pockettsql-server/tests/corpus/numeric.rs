use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "numeric_exact_unary_functions",
            setup: "CREATE TABLE UnaryNumbers(d DECIMAL(30,8)); INSERT UnaryNumbers VALUES(-123456789012345.12345678);",
            query: "SELECT ABS(d), CAST(FLOOR(d) AS BIGINT), CAST(CEILING(d) AS BIGINT), ROUND(d,256), ROUND(d,-100), ROUND(d,2,1), ROUND(CAST(123 AS BIGINT),-100) FROM UnaryNumbers",
            expected_rows: vec![vec!["123456789012345.12345678","-123456789012346","-123456789012345","-123456789012345.12345678","0.00000000","-123456789012345.12000000","0"]],
        },
        Scenario {
            name: "numeric_small_integer_promotions",
            setup: "",
            query: "SELECT ABS(CAST(-32768 AS SMALLINT)), ROUND(CAST(255 AS TINYINT),-1), ROUND(CAST(32767 AS SMALLINT),-1), -CAST(255 AS TINYINT), ~CAST(1 AS TINYINT), POWER(2,-1), DATALENGTH(-CAST(1 AS TINYINT)), DATALENGTH(CEILING(CAST(1 AS TINYINT))), DATALENGTH(FLOOR(CAST(1 AS SMALLINT)))",
            expected_rows: vec![vec!["32768","260","32770","-255","254","0","2","4","4"]],
        },
        Scenario {
            name: "numeric_nullif_intermediate_width",
            setup: "",
            query: "SELECT DATALENGTH(NULLIF(1,2)), DATALENGTH(NULLIF(CAST(1 AS INT),2)), DATALENGTH(NULLIF(1+0,2)), DATALENGTH(NULLIF(255,1)), DATALENGTH(NULLIF(256,1)), DATALENGTH(NULLIF(32768,1))",
            expected_rows: vec![vec!["1","4","4","1","2","4"]],
        },
        Scenario {
            name: "numeric_comparison_precedence",
            setup: "",
            // sqlcmd clips NULL to the display width. NullTransport.cs checks native fields.
            query: "SELECT CAST(NULLIF(1,'1') AS INT), CAST(NULLIF('01',1) AS VARCHAR(4)), NULLIF('02',1), CAST(NULLIF('a' COLLATE SQL_Latin1_General_CP1_CI_AS,'A') AS VARCHAR(4)), CAST(NULLIF('a','a ') AS VARCHAR(4)), NULLIF('1','01'); SELECT CASE WHEN 1 IN ('1','2') THEN 1 ELSE 0 END, CASE WHEN '02' IN (1,2) THEN 1 ELSE 0 END, CASE WHEN 2 BETWEEN '1' AND '3' THEN 1 ELSE 0 END, CASE '01' WHEN 1 THEN 1 ELSE 0 END",
            expected_rows: vec![vec!["NULL","NULL","02","NULL","NULL","1"],vec!["1","1","1","1"]],
        },
        Scenario {
            name: "numeric_comparison_subquery",
            setup: "CREATE TABLE MatchKey (id INT, k VARCHAR(10)); INSERT MatchKey VALUES(1,'01'),(2,'02'),(3,NULL);",
            query: "SELECT m.id FROM MatchKey m WHERE m.id IN (SELECT n.k FROM MatchKey n WHERE n.id=m.id) ORDER BY m.id; SELECT CASE WHEN '02' IN (SELECT 2) THEN 1 ELSE 0 END, CASE WHEN 3 NOT IN (SELECT k FROM MatchKey) THEN 1 ELSE 0 END",
            expected_rows: vec![vec!["1"],vec!["2"],vec!["1","0"]],
        },
        Scenario {
            name: "numeric_datalength_fixed_types",
            setup: "",
            query: "SELECT DATALENGTH(CAST(1 AS tinyint)),DATALENGTH(CAST(1 AS bigint)),DATALENGTH(CAST(1 AS decimal(6,2))), DATALENGTH(CAST('2020-01-01' AS date)),DATALENGTH(CAST(NULL AS bigint)), DATALENGTH(SUM(CAST(1 AS decimal(6,2))))",
            expected_rows: vec![vec!["1","8","5","3","NULL","5"]],
        },
        Scenario {
            name: "numeric_binary_width_and_style",
            setup: "",
            // sqlcmd prefixes binary NULL with 0x. NullTransport.cs checks the raw result.
            query: "SELECT CONVERT(VARCHAR(20), CAST('abc' AS BINARY(5)),2), CONVERT(VARCHAR(20),CAST(N'A' AS VARBINARY(5)),2), CONVERT(VARCHAR(20),CAST(258 AS BINARY(1)),2),CONVERT(VARCHAR(20),CAST(258 AS VARBINARY(8)),2), CONVERT(VARCHAR(20), CONVERT(BINARY(4),'0x41FF',1),2), CONVERT(VARCHAR(20),CONVERT(VARBINARY(3),'41424344',2),2), CONVERT(VARCHAR(16),TRY_CONVERT(VARBINARY(8),'bad',2),2), CONVERT(VARCHAR(16),TRY_CONVERT(VARBINARY(8),'0xFF',2),2)",
            expected_rows: vec![vec!["6162630000","4100","02","00000102","41FF0000","414243","NULL","NULL"]],
        },
        Scenario {
            name: "numeric_binary_signed_roundtrip",
            setup: "",
            query: "SELECT CAST(0x0102 AS int),CAST(0xFF AS int),CAST(0xFFFFFFFF AS int), CAST(CAST(-123 AS BINARY(2)) AS SMALLINT), CAST(0xFFFF AS TINYINT)",
            expected_rows: vec![vec!["258","255","-1","-123","255"]],
        },
        Scenario {
            name: "numeric_wide_exact_aggregates",
            setup: "CREATE TABLE WideAgg(n DECIMAL(30,8), v BIGINT, t TINYINT, s SMALLINT); INSERT WideAgg VALUES(123456789012345.12345678,9007199254740993,200,30000),(123456789012345.12345680,9007199254740993,200,30000);",
            query: "SELECT SUM(n), AVG(n), AVG(v), SUM(t), SUM(s) FROM WideAgg",
            expected_rows: vec![vec!["246913578024690.24691358", "123456789012345.12345679", "9007199254740993", "400", "60000"]],
        },
        Scenario {
            name: "numeric_moving_exact_averages",
            setup: "CREATE TABLE RunningAgg(i INT, n DECIMAL(10,2), v INT); INSERT RunningAgg VALUES (1, NULL, NULL),(2, 1.11,-5),(3,1.12,2),(4,NULL,NULL);",
            query: "SELECT AVG(n) OVER(ORDER BY i ROWS BETWEEN 1 PRECEDING AND CURRENT ROW), AVG(v) OVER(ORDER BY i ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM RunningAgg ORDER BY i",
            expected_rows: vec![vec!["NULL","NULL"],vec!["1.110000","-5"],vec!["1.115000","-1"],vec!["1.120000","2"]],
        },
        Scenario {
            name: "coercion_integer_precedence",
            setup: "",
            query: "SELECT 1 + '2', N'12' + 3, '1' + '2', 2 * '7', '8' - 1, '7' / 2;",
            expected_rows: vec![vec!["3", "15", "12", "14", "7", "3"]],
        },
        Scenario {
            name: "coercion_invalid_numeric_addition",
            setup: "",
            query: "BEGIN TRY SELECT 1 + 'oops'; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH;",
            expected_rows: vec![vec!["245"]],
        },
        Scenario {
            name: "coercion_text_decimal_money",
            setup: "",
            query: "SELECT TRY_CAST('1.2' AS INT), TRY_CONVERT(INT, 1.9), CAST(-1.9 AS INT), CAST(CAST(1.9 AS MONEY) AS INT), TRY_CAST('9223372036854775808' AS BIGINT);",
            expected_rows: vec![vec!["NULL", "1", "-1", "2", "NULL"]],
        },
        Scenario {
            name: "coercion_bit_numeric_inputs",
            setup: "",
            query: "SELECT CAST(0.01 AS BIT), CAST(-0.01 AS BIT), CAST(0.00 AS BIT), TRY_CONVERT(BIT, '2'), CAST(1.2E0 AS BIT);",
            expected_rows: vec![vec!["1", "1", "0", "1", "1"]],
        },
        Scenario {
            name: "coercion_fixed_width_padding",
            setup: "",
            query: "SELECT DATALENGTH(CAST('ab' AS CHAR(5))), DATALENGTH(CONVERT(NCHAR(5),N'ab')), LEN(CAST('ab' AS CHAR(5))), DATALENGTH(CAST('ab' AS VARCHAR(5)));",
            expected_rows: vec![vec!["5", "10", "2", "2"]],
        },
        Scenario {
            name: "coercion_bigint_overflow",
            setup: "",
            query: "DECLARE @n BIGINT = 9223372036854775807; BEGIN TRY SELECT @n + 1; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH;",
            expected_rows: vec![vec!["8115"]],
        },
        Scenario {
            name: "numeric_int_div_and_mod_negative_signs",
            setup: "",
            query: "SELECT -7 / 2 AS D1, 7 / -2 AS D2, -7 / -2 AS D3, -7 % 2 AS M1, 7 % -2 AS M2, -7 % -2 AS M3;",
            expected_rows: vec![vec!["-3", "-3", "3", "-1", "1", "-1"]],
        },
        Scenario {
            name: "numeric_decimal_scale_and_comparison",
            setup: "",
            query: "SELECT CAST(12.345 AS DECIMAL(10,2)) AS Rnd, CAST(1.50 AS DECIMAL(10,2)) * CAST(2.0 AS DECIMAL(10,1)) AS Prod, CASE WHEN CAST(1.50 AS DECIMAL(10,2)) = CAST(1.5 AS DECIMAL(10,1)) THEN 1 ELSE 0 END AS EqDec;",
            expected_rows: vec![vec!["12.35", "3.000", "1"]],
        },
        Scenario {
            name: "numeric_bit_and_money_conversions",
            setup: "",
            query: "SELECT CAST(42 AS BIT) AS B1, CAST(-5 AS BIT) AS B2, CAST(0 AS BIT) AS B0, CAST(N'true' AS BIT) AS BT, CAST(19.95 AS DECIMAL(10,2)) AS DecV;",
            expected_rows: vec![vec!["1", "1", "0", "1", "19.95"]],
        },
        Scenario {
            name: "numeric_abs_sign_round_trunc_ceil_floor",
            setup: "",
            query: "SELECT ABS(-42) AS A, SIGN(-15) AS S1, SIGN(0) AS S0, SIGN(99) AS S2, ROUND(123.456, 2) AS R2, ROUND(123.456, 2, 1) AS Tr2, CEILING(-2.3) AS CNeg, FLOOR(-2.3) AS FNeg;",
            expected_rows: vec![vec!["42", "-1", "0", "1", "123.460", "123.450", "-2", "-3"]],
        },
        Scenario {
            name: "numeric_power_sqrt_log_exp",
            setup: "",
            query: "SELECT CAST(POWER(2, 10) AS INT) AS P, CAST(SQRT(144) AS INT) AS Sq, CAST(ROUND(LOG10(1000), 4) AS DECIMAL(10,2)) AS L10, CAST(ROUND(LOG(EXP(2)), 4) AS DECIMAL(10,2)) AS LnE;",
            expected_rows: vec![vec!["1024", "12", "3.00", "2.00"]],
        },
        Scenario {
            name: "numeric_bitwise_operators",
            setup: "",
            query: "SELECT (6 & 3) AS BAnd, (6 | 3) AS BOr, (6 ^ 3) AS BXor, (~5) AS BNot;",
            expected_rows: vec![vec!["2", "7", "5", "-6"]],
        },
        Scenario {
            name: "numeric_try_cast_and_try_convert",
            setup: "",
            query: "SELECT TRY_CAST(N'123' AS INT) AS GoodInt, TRY_CAST(N'abc' AS INT) AS BadInt, TRY_CONVERT(DECIMAL(10,2), N'12.5') AS GoodDec, TRY_CONVERT(DATE, N'not-a-date') AS BadDate;",
            expected_rows: vec![vec!["123", "NULL", "12.50", "NULL"]],
        },
        Scenario {
            name: "numeric_divide_by_zero_try_catch",
            setup: "",
            query: "BEGIN TRY SELECT 1 / 0 AS Bad; END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS ErrNum; END CATCH;",
            expected_rows: vec![vec!["8134"]],
        },
    ]
}
