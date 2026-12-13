use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "meta_object_id_name_definition_type_name",
            setup: "CREATE TABLE MetaTbl (Id INT PRIMARY KEY, V NVARCHAR(10));\nGO\nCREATE VIEW dbo.MetaView AS SELECT Id, V FROM MetaTbl;",
            query: "SELECT CASE WHEN OBJECT_ID(N'dbo.MetaTbl') IS NOT NULL THEN 1 ELSE 0 END AS HasTbl, OBJECT_NAME(OBJECT_ID(N'dbo.MetaTbl')) AS ObjN, CASE WHEN OBJECT_DEFINITION(OBJECT_ID(N'dbo.MetaView')) LIKE N'%MetaTbl%' THEN 1 ELSE 0 END AS HasDef, TYPE_NAME(56) AS IntName, TYPE_NAME(231) AS NvName;",
            expected_rows: vec![vec!["1", "MetaTbl", "1", "int", "nvarchar"]],
        },
        Scenario {
            name: "meta_columnproperty_checks",
            setup: "CREATE TABLE CpTbl (Id INT IDENTITY(1,1) PRIMARY KEY, Name NVARCHAR(25) NOT NULL, Calc AS (Id + 1));",
            query: "SELECT COLUMNPROPERTY(OBJECT_ID(N'dbo.CpTbl'), N'Id', N'IsIdentity') AS IsId, COLUMNPROPERTY(OBJECT_ID(N'dbo.CpTbl'), N'Name', N'AllowsNull') AS NullName, COLUMNPROPERTY(OBJECT_ID(N'dbo.CpTbl'), N'Name', N'CharMaxLen') AS MaxLen, COLUMNPROPERTY(OBJECT_ID(N'dbo.CpTbl'), N'Calc', N'IsComputed') AS IsComp;",
            expected_rows: vec![vec!["1", "0", "25", "1"]],
        },
        Scenario {
            name: "meta_db_schema_and_isnumeric",
            setup: "",
            query: "SELECT SCHEMA_NAME() AS DefSchema, SCHEMA_NAME(SCHEMA_ID(N'dbo')) AS DboName, ISNUMERIC(N'123.45') AS Num1, ISNUMERIC(N'-42') AS Num2, ISNUMERIC(N'abc') AS NotNum;",
            expected_rows: vec![vec!["dbo", "dbo", "1", "1", "0"]],
        },
        Scenario {
            name: "meta_sys_catalog_views",
            setup: "CREATE TABLE SysA (Id INT PRIMARY KEY, Val INT NOT NULL DEFAULT 0); CREATE TABLE SysB (Id INT PRIMARY KEY, AId INT FOREIGN KEY REFERENCES SysA(Id)); CREATE SEQUENCE dbo.SysSeq START WITH 1;\nGO\nCREATE VIEW dbo.SysV AS SELECT Id FROM SysA;",
            query: "SELECT (SELECT COUNT(*) FROM sys.tables WHERE name IN (N'SysA', N'SysB')) AS TblCnt, (SELECT COUNT(*) FROM sys.views WHERE name = N'SysV') AS ViewCnt, (SELECT COUNT(*) FROM sys.foreign_keys WHERE parent_object_id = OBJECT_ID(N'dbo.SysB')) AS FkCnt, (SELECT COUNT(*) FROM sys.default_constraints WHERE parent_object_id = OBJECT_ID(N'dbo.SysA')) AS DfCnt, (SELECT COUNT(*) FROM sys.sequences WHERE name = N'SysSeq') AS SeqCnt;",
            expected_rows: vec![vec!["2", "1", "1", "1", "1"]],
        },
        Scenario {
            name: "meta_information_schema_views",
            setup: "CREATE TABLE InfoT (Id INT PRIMARY KEY, Title NVARCHAR(50) NOT NULL);",
            query: "SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA = N'dbo' AND TABLE_NAME = N'InfoT'; SELECT COLUMN_NAME, DATA_TYPE FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_NAME = N'InfoT' ORDER BY ORDINAL_POSITION;",
            expected_rows: vec![
                vec!["1"],
                vec!["Id", "int"],
                vec!["Title", "nvarchar"],
            ],
        },
    ]
}
