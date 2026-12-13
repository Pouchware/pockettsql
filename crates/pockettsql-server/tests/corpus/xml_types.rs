use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "xml_methods_value_exist_query_nodes",
            setup: "CREATE TABLE dbo.XmlDocs (Id INT PRIMARY KEY, Doc XML NOT NULL);\nGO\nINSERT INTO dbo.XmlDocs VALUES (1, N'<order id=\"42\"><item sku=\"A1\" qty=\"3\"/><item sku=\"B2\" qty=\"5\"/></order>');",
            query: "SELECT
                Doc.value('(/order/@id)[1]', 'INT') AS OrderId,
                Doc.exist('/order/item[@sku=\"B2\"]') AS HasB2,
                CAST(Doc.query('/order/item[@sku=\"A1\"]') AS NVARCHAR(200)) AS FirstItem
                FROM dbo.XmlDocs;
                SELECT
                x.c.value('@sku', 'NVARCHAR(10)') AS Sku,
                x.c.value('@qty', 'INT') AS Qty
                FROM dbo.XmlDocs CROSS APPLY Doc.nodes('/order/item') AS x(c)
                ORDER BY Sku;",
            expected_rows: vec![
                vec!["42", "1", r#"<item sku="A1" qty="3"/>"#],
                vec!["A1", "3"],
                vec!["B2", "5"],
            ],
        },
        Scenario {
            name: "xml_for_xml_modes",
            setup: "CREATE TABLE dbo.XmlPeople (Id INT PRIMARY KEY, Name NVARCHAR(20), Note NVARCHAR(20) NULL);\nGO\nINSERT INTO dbo.XmlPeople VALUES (1, N'Ada', NULL);",
            query: "SELECT Id, Name FROM dbo.XmlPeople FOR XML PATH('Person'), ROOT('People');
                SELECT Id, Name, Note FROM dbo.XmlPeople FOR XML RAW('Row'), ELEMENTS XSINIL;",
            expected_rows: vec![
                vec![r#"<People><Person><Id>1</Id><Name>Ada</Name></Person></People>"#],
                vec![r#"<Row xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Id>1</Id><Name>Ada</Name><Note xsi:nil="true"/></Row>"#],
            ],
        },
        Scenario {
            name: "xml_preparedocument_and_openxml",
            setup: "",
            query: "DECLARE @h INT;
                DECLARE @doc NVARCHAR(500) = N'<root><row Id=\"10\" Name=\"First\"/><row Id=\"20\" Name=\"Second\"/></root>';
                EXEC sp_xml_preparedocument @h OUTPUT, @doc;
                SELECT Id, Name FROM OPENXML(@h, '/root/row', 1) WITH (Id INT, Name NVARCHAR(20)) ORDER BY Id;
                EXEC sp_xml_removedocument @h;",
            expected_rows: vec![vec!["10", "First"], vec!["20", "Second"]],
        },
        Scenario {
            name: "hierarchyid_parse_tostring_level_ancestor_reparent",
            setup: "CREATE TABLE dbo.OrgNodes (Id INT PRIMARY KEY, Node HIERARCHYID NOT NULL);\nGO\nINSERT INTO dbo.OrgNodes VALUES (1, hierarchyid::Parse('/')), (2, hierarchyid::Parse('/1/')), (3, hierarchyid::Parse('/1/2/')), (4, hierarchyid::Parse('/2/'));",
            query: "DECLARE @root HIERARCHYID = hierarchyid::Parse('/1/');
                DECLARE @newParent HIERARCHYID = hierarchyid::Parse('/2/');
                SELECT
                    Id,
                    Node.ToString() AS PathStr,
                    Node.GetLevel() AS Lvl,
                    Node.IsDescendantOf(@root) AS Under1,
                    Node.GetAncestor(1).ToString() AS ParentStr
                FROM dbo.OrgNodes
                ORDER BY Id;
                SELECT hierarchyid::Parse('/1/2/').GetReparentedValue(@root, @newParent).ToString() AS Reparented;",
            expected_rows: vec![
                vec!["1", "/", "0", "0", "NULL"],
                vec!["2", "/1/", "1", "1", "/"],
                vec!["3", "/1/2/", "2", "1", "/1/"],
                vec!["4", "/2/", "1", "0", "/"],
                vec!["/2/2/"],
            ],
        },
        Scenario {
            name: "sql_variant_and_property",
            setup: "CREATE TABLE dbo.VarBag (Id INT PRIMARY KEY, Val SQL_VARIANT NULL);\nGO\nINSERT INTO dbo.VarBag VALUES (1, CAST(42 AS INT));\nINSERT INTO dbo.VarBag VALUES (2, CAST(N'hello' AS NVARCHAR(20)));",
            query: "SELECT
                Id,
                CAST(SQL_VARIANT_PROPERTY(Val, 'BaseType') AS NVARCHAR(30)) AS BaseTy,
                CAST(Val AS NVARCHAR(30)) AS ValStr
                FROM dbo.VarBag ORDER BY Id;",
            expected_rows: vec![vec!["1", "int", "42"], vec!["2", "nvarchar", "hello"]],
        },
    ]
}
