use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "auto_mode_nests_the_tables_of_a_join",
            setup: "CREATE TABLE NestA (id INT, n VARCHAR(9)); CREATE TABLE NestB (bid INT, aid INT, t VARCHAR(9)); CREATE TABLE NestC (cid INT, b INT, u VARCHAR(9)); INSERT NestA VALUES (1, 'x'), (2, 'y'), (3, NULL); INSERT NestB VALUES (1, 1, 'p'), (2, 1, 'q'), (3, 2, NULL); INSERT NestC VALUES (1, 1, 'k'), (2, 1, 'l'), (3, 3, 'm');",
            query: "SELECT a.id, b.t, a.n, c.u FROM NestA a LEFT JOIN NestB b ON b.aid = a.id LEFT JOIN NestC c ON c.b = b.bid ORDER BY a.id, b.bid, c.cid FOR JSON AUTO, ROOT('r');
                    SELECT n, t FROM NestA LEFT JOIN dbo.NestB ON aid = id ORDER BY id, bid FOR JSON AUTO, INCLUDE_NULL_VALUES;
                    SELECT 1 AS k, t, n, id + 1 AS e FROM NestA JOIN NestB ON aid = id ORDER BY id, bid FOR JSON AUTO;
                    SELECT b.*, a.* FROM NestA a JOIN NestB b ON aid = id ORDER BY id, bid FOR JSON AUTO, WITHOUT_ARRAY_WRAPPER;
                    SELECT a.id, d.v FROM NestA a CROSS APPLY (VALUES (a.id), (a.id + 1)) d(v) ORDER BY a.id, d.v FOR JSON AUTO;
                    SELECT a.id, j.value FROM NestA a CROSS APPLY OPENJSON('[5,6]') j ORDER BY a.id, j.[key] FOR JSON AUTO;
                    SELECT id, (SELECT t, z.n FROM NestB JOIN NestA z ON z.id = aid WHERE aid = a.id ORDER BY bid FOR JSON AUTO) AS j FROM NestA a ORDER BY id FOR JSON PATH;
                    SELECT * FROM NestA a JOIN dbo.NestB ON aid = id ORDER BY id, bid FOR XML AUTO;
                    SELECT 1 AS k, t, n FROM NestA JOIN NestB ON aid = id ORDER BY id, bid FOR XML AUTO;
                    SELECT id, n FROM NestA UNION ALL SELECT bid, t FROM NestB FOR XML AUTO;
                    BEGIN TRY EXEC ('SELECT a.id, b.t + a.n FROM NestA a JOIN NestB b ON b.aid = a.id FOR JSON AUTO') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_MESSAGE() AS m END CATCH;
                    BEGIN TRY EXEC ('SELECT value FROM OPENJSON(''[5,6]'') FOR JSON AUTO') END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS n, ERROR_MESSAGE() AS m END CATCH;",
            expected_rows: vec![
                vec!["{\"r\":[{\"id\":1,\"n\":\"x\",\"b\":[{\"t\":\"p\",\"c\":[{\"u\":\"k\"},{\"u\":\"l\"}]},{\"t\":\"q\",\"c\":[{}]}]},{\"id\":2,\"n\":\"y\",\"b\":[{\"c\":[{\"u\":\"m\"}]}]},{\"id\":3,\"b\":[{\"c\":[{}]}]}]}"],
                vec!["[{\"n\":\"x\",\"dbo.NestB\":[{\"t\":\"p\"},{\"t\":\"q\"}]},{\"n\":\"y\",\"dbo.NestB\":[{\"t\":null}]},{\"n\":null,\"dbo.NestB\":[{\"t\":null}]}]"],
                vec!["[{\"k\":1,\"t\":\"p\",\"NestA\":[{\"n\":\"x\",\"e\":2}]},{\"k\":1,\"t\":\"q\",\"NestA\":[{\"n\":\"x\",\"e\":2}]},{\"k\":1,\"NestA\":[{\"n\":\"y\",\"e\":3}]}]"],
                vec!["{\"bid\":1,\"aid\":1,\"t\":\"p\",\"a\":[{\"id\":1,\"n\":\"x\"}]},{\"bid\":2,\"aid\":1,\"t\":\"q\",\"a\":[{\"id\":1,\"n\":\"x\"}]},{\"bid\":3,\"aid\":2,\"a\":[{\"id\":2,\"n\":\"y\"}]}"],
                vec!["[{\"id\":1,\"d\":[{\"v\":1},{\"v\":2}]},{\"id\":2,\"d\":[{\"v\":2},{\"v\":3}]},{\"id\":3,\"d\":[{\"v\":3},{\"v\":4}]}]"],
                vec!["[{\"id\":1,\"value\":\"5\"},{\"id\":1,\"value\":\"6\"},{\"id\":2,\"value\":\"5\"},{\"id\":2,\"value\":\"6\"},{\"id\":3,\"value\":\"5\"},{\"id\":3,\"value\":\"6\"}]"],
                vec!["[{\"id\":1,\"j\":[{\"t\":\"p\",\"z\":[{\"n\":\"x\"}]},{\"t\":\"q\",\"z\":[{\"n\":\"x\"}]}]},{\"id\":2,\"j\":[{\"z\":[{\"n\":\"y\"}]}]},{\"id\":3}]"],
                vec!["<a id=\"1\" n=\"x\"><dbo.NestB bid=\"1\" aid=\"1\" t=\"p\"/><dbo.NestB bid=\"2\" aid=\"1\" t=\"q\"/></a><a id=\"2\" n=\"y\"><dbo.NestB bid=\"3\" aid=\"2\"/></a>"],
                vec!["<NestB k=\"1\" t=\"p\"><NestA n=\"x\"/></NestB><NestB k=\"1\" t=\"q\"><NestA n=\"x\"/></NestB><NestB k=\"1\"><NestA n=\"y\"/></NestB>"],
                vec!["<NestA id=\"1\" n=\"x\"/><NestA id=\"2\" n=\"y\"/><NestA id=\"3\"/><NestA id=\"1\" n=\"p\"/><NestA id=\"2\" n=\"q\"/><NestA id=\"3\"/>"],
                vec!["13605", "Column expressions and data sources without names or aliases cannot be formatted as JSON text using FOR JSON clause. Add alias to the unnamed column or table."],
                vec!["13600", "FOR JSON AUTO requires at least one table for generating JSON objects. Use FOR JSON PATH or add a FROM clause with a table name."],
            ],
        },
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
