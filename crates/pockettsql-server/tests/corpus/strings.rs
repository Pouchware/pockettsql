use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "strings_len_vs_datalength",
            setup: "",
            query: "SELECT LEN(N'abc   ') AS LenTrim, LEN(N'   ') AS LenBlank, DATALENGTH(N'abc   ') AS DlNv, DATALENGTH('abc   ') AS DlV;",
            expected_rows: vec![vec!["3", "0", "12", "6"]],
        },
        Scenario {
            name: "strings_substring_start_edge_cases",
            setup: "",
            query: "SELECT SUBSTRING(N'abcdef', 2, 3) AS S1, SUBSTRING(N'abcdef', 0, 3) AS S0, SUBSTRING(N'abcdef', -1, 4) AS SNeg, SUBSTRING(N'abcdef', 5, 10) AS SOver;",
            expected_rows: vec![vec!["bcd", "ab", "ab", "ef"]],
        },
        Scenario {
            name: "strings_charindex_and_patindex",
            setup: "",
            query: "SELECT CHARINDEX(N'bc', N'abcabc') AS Ci1, CHARINDEX(N'bc', N'abcabc', 3) AS Ci2, PATINDEX(N'%[0-9][0-9]%', N'id=42ok') AS Pi1, PATINDEX(N'id%', N'id=42') AS Pi2;",
            expected_rows: vec![vec!["2", "5", "4", "1"]],
        },
        Scenario {
            name: "strings_left_right_ltrim_rtrim_trim",
            setup: "",
            query: "SELECT LEFT(N'hello', 2) AS L, RIGHT(N'hello', 2) AS R, REPLACE(LTRIM(N'  hi  '), N' ', N'.') AS Lt, REPLACE(RTRIM(N'  hi  '), N' ', N'.') AS Rt, TRIM(N'xy' FROM N'xyhelloyx') AS Tr;",
            expected_rows: vec![vec!["he", "lo", "hi..", "..hi", "hello"]],
        },
        Scenario {
            name: "strings_replace_ci_as_and_translate",
            setup: "",
            query: "SELECT REPLACE(N'FooBarFOO', N'foo', N'baz') AS RepCi, TRANSLATE(N'2*[3+4]/{7-2}', N'[]{}', N'()()') AS Trn;",
            expected_rows: vec![vec!["bazBarbaz", "2*(3+4)/(7-2)"]],
        },
        Scenario {
            name: "strings_stuff_replicate_space_reverse",
            setup: "",
            query: "SELECT STUFF(N'abcdef', 2, 3, N'XYZ') AS Stf, REPLICATE(N'ab', 3) AS Rep, DATALENGTH(SPACE(4)) AS SpLen, REVERSE(N'abcde') AS Rev;",
            expected_rows: vec![vec!["aXYZef", "ababab", "4", "edcba"]],
        },
        Scenario {
            name: "strings_concat_and_concat_ws_and_plus_null",
            setup: "",
            query: "SELECT CONCAT(N'a', NULL, 123) AS C1, CONCAT_WS(N'-', N'a', NULL, N'b', 99) AS Cws, N'a' + NULL AS PlusNull;",
            expected_rows: vec![vec!["a123", "a-b-99", "NULL"]],
        },
        Scenario {
            name: "strings_quotename_and_parsename",
            setup: "",
            query: "SELECT QUOTENAME(N'my]col') AS Q1, QUOTENAME(N'abc', N'''') AS Q2, PARSENAME(N'srv.db.dbo.tbl', 1) AS P1, PARSENAME(N'srv.db.dbo.tbl', 3) AS P3, PARSENAME(N'a.b', 4) AS P4;",
            expected_rows: vec![vec!["[my]]col]", "'abc'", "tbl", "db", "NULL"]],
        },
        Scenario {
            name: "strings_ascii_unicode_char_nchar",
            setup: "",
            query: "SELECT ASCII(N'A') AS AscA, UNICODE(N'İ') AS UniI, CHAR(65) AS ChA, NCHAR(304) AS NchI;",
            expected_rows: vec![vec!["65", "304", "A", "İ"]],
        },
        Scenario {
            name: "strings_like_escape_char_classes_and_cias_groupby",
            setup: "CREATE TABLE TagsCi (T NVARCHAR(20)); INSERT INTO TagsCi VALUES (N'Foo'), (N'foo   '), (N'FOO'), (N'a5b'), (N'10%ok');",
            query: "SELECT COUNT(*) FROM (SELECT T FROM TagsCi GROUP BY T) g; SELECT COUNT(*) FROM TagsCi WHERE T LIKE N'%10!%%' ESCAPE N'!'; SELECT COUNT(*) FROM TagsCi WHERE T LIKE N'[a-c][0-9][^z]';",
            expected_rows: vec![vec!["3"], vec!["1"], vec!["1"]],
        },
        Scenario {
            name: "strings_like_trailing_blanks",
            setup: "CREATE TABLE LikeBlank (a CHAR(3), b NCHAR(3), c VARCHAR(5) CHECK (c LIKE '[A-Z]'), d NVARCHAR(5));
                    INSERT LikeBlank VALUES ('U', N'U', 'U ', N'U ');",
            query: "SELECT COUNT(*) FROM LikeBlank WHERE a LIKE 'U'; SELECT COUNT(*) FROM LikeBlank WHERE a NOT LIKE 'U';
                    SELECT COUNT(*) FROM LikeBlank WHERE a LIKE N'U'; SELECT COUNT(*) FROM LikeBlank WHERE b LIKE 'U';
                    SELECT COUNT(*) FROM LikeBlank WHERE c LIKE 'U'; SELECT COUNT(*) FROM LikeBlank WHERE d LIKE N'U';
                    SELECT COUNT(*) FROM LikeBlank WHERE a LIKE '__'; SELECT COUNT(*) FROM LikeBlank WHERE a LIKE '____';
                    SELECT COUNT(*) FROM LikeBlank WHERE c LIKE 'U   '; SELECT COUNT(*) FROM LikeBlank WHERE a LIKE '%U';
                    SELECT PATINDEX('U', a), PATINDEX('%U', a), PATINDEX(N'U', b), PATINDEX('%U', c), PATINDEX('% ', a), PATINDEX('', ' ') FROM LikeBlank;
                    SELECT PATINDEX('%[^ ]', 'ab  '), PATINDEX('a_', 'ab  '), PATINDEX('%a', N'ba ');
                    SELECT COUNT(*) FROM LikeBlank x JOIN LikeBlank y ON x.a = y.a JOIN LikeBlank z ON z.c = y.c
                      WHERE x.a LIKE 'U' AND y.c LIKE 'U' AND x.d NOT LIKE N'U' AND z.b NOT LIKE N'U';",
            expected_rows: vec![
                vec!["1"], vec!["0"], vec!["0"], vec!["0"], vec!["1"], vec!["0"], vec!["1"], vec!["0"], vec!["0"], vec!["1"],
                vec!["1", "1", "0", "1", "2", "1"], vec!["2", "1", "0"], vec!["1"],
            ],
        },
    ]
}
