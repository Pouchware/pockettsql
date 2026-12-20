use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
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
