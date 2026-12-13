use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "json_value_query_isjson",
            setup: "",
            query: r#"SELECT ISJSON(N'{"a":1}') AS OkJ, ISJSON(N'{bad') AS BadJ, JSON_VALUE(N'{"a":{"b":"hi"},"arr":[1,2]}', N'$.a.b') AS ValB, JSON_VALUE(N'{"arr":[1,2]}', N'$.arr') AS ScalarNull, JSON_QUERY(N'{"arr":[1,2]}', N'$.arr') AS QArr;"#,
            expected_rows: vec![vec!["1", "0", "hi", "NULL", "[1,2]"]],
        },
        Scenario {
            name: "json_modify_delete_and_strict",
            setup: "",
            query: r#"SELECT JSON_VALUE(JSON_MODIFY(N'{"a":1,"b":2}', N'$.b', NULL), N'$.b') AS DeletedB, JSON_VALUE(JSON_MODIFY(N'{"a":1}', N'strict $.a', 9), N'$.a') AS StrictA;"#,
            expected_rows: vec![vec!["NULL", "9"]],
        },
        Scenario {
            name: "json_openjson_default_and_as_json",
            setup: "",
            query: r#"SELECT [key], [value], [type] FROM OPENJSON(N'{"k":"v","n":5}') ORDER BY [key]; SELECT j.Id, j.Tags FROM OPENJSON(N'[{"Id":1,"Tags":["x","y"]}]') WITH (Id INT, Tags NVARCHAR(MAX) AS JSON) j;"#,
            expected_rows: vec![
                vec!["k", "v", "1"],
                vec!["n", "5", "2"],
                vec!["1", r#"["x","y"]"#],
            ],
        },
        Scenario {
            name: "json_for_json_path_options",
            setup: "CREATE TABLE JOpts (Id INT PRIMARY KEY, Name NVARCHAR(20) NULL); INSERT INTO JOpts VALUES (1, NULL), (2, N'Bob');",
            query: "SELECT Id, Name FROM JOpts ORDER BY Id FOR JSON PATH, ROOT('items'), INCLUDE_NULL_VALUES; SELECT Id FROM JOpts WHERE Id = 2 FOR JSON PATH, WITHOUT_ARRAY_WRAPPER;",
            expected_rows: vec![
                vec![r#"{"items":[{"Id":1,"Name":null},{"Id":2,"Name":"Bob"}]}"#],
                vec![r#"{"Id":2}"#],
            ],
        },
        Scenario {
            name: "json_for_json_auto",
            setup: "CREATE TABLE JAuto (Id INT PRIMARY KEY, Title NVARCHAR(20)); INSERT INTO JAuto VALUES (1, N'One'), (2, N'Two');",
            query: "SELECT Id, Title FROM JAuto ORDER BY Id FOR JSON AUTO;",
            expected_rows: vec![vec![r#"[{"Id":1,"Title":"One"},{"Id":2,"Title":"Two"}]"#]],
        },
        Scenario {
            name: "xml_for_xml_path_stuff_concatenation",
            setup: "CREATE TABLE XmlTags (Grp NVARCHAR(10), Tag NVARCHAR(10)); INSERT INTO XmlTags VALUES (N'G1', N'b'), (N'G1', N'a'), (N'G2', N'z');",
            query: "SELECT DISTINCT t1.Grp, STUFF((SELECT N',' + t2.Tag FROM XmlTags t2 WHERE t2.Grp = t1.Grp ORDER BY t2.Tag FOR XML PATH(N'')), 1, 1, N'') AS Csv FROM XmlTags t1 ORDER BY t1.Grp;",
            expected_rows: vec![vec!["G1", "a,b"], vec!["G2", "z"]],
        },
    ]
}
