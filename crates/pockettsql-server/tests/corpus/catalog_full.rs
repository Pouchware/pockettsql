use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "catalog_full_sys_views",
            setup: "CREATE SCHEMA sales;\nGO\nCREATE TABLE sales.Customers (Id INT IDENTITY(1,1) PRIMARY KEY, Email NVARCHAR(100) NOT NULL UNIQUE, Tier INT NOT NULL DEFAULT 1);\nGO\nCREATE TABLE sales.Orders (Id INT PRIMARY KEY, CustomerId INT NOT NULL FOREIGN KEY REFERENCES sales.Customers(Id));\nGO\nCREATE INDEX IX_Orders_Customer ON sales.Orders(CustomerId);\nGO\nCREATE VIEW sales.v_CustomerOrders AS SELECT c.Id, c.Email, o.Id AS OrderId FROM sales.Customers c JOIN sales.Orders o ON o.CustomerId = c.Id;\nGO\nCREATE PROCEDURE sales.usp_GetCustomers AS BEGIN SELECT COUNT(*) AS Cnt FROM sales.Customers; END;\nGO\nCREATE SYNONYM dbo.CustSyn FOR sales.Customers;\nGO\nEXEC sp_addextendedproperty N'MS_Description', N'Customer master table', N'SCHEMA', N'sales', N'TABLE', N'Customers';",
            query: "SELECT
                (SELECT COUNT(*) FROM sys.schemas WHERE name = N'sales') AS HasSchema,
                (SELECT COUNT(*) FROM sys.tables WHERE name IN (N'Customers', N'Orders')) AS TblCnt,
                (SELECT COUNT(*) FROM sys.columns WHERE object_id = OBJECT_ID(N'sales.Customers')) AS ColCnt,
                (SELECT COUNT(*) FROM sys.indexes WHERE object_id = OBJECT_ID(N'sales.Orders') AND name = N'IX_Orders_Customer') AS IdxCnt,
                (SELECT COUNT(*) FROM sys.foreign_keys WHERE parent_object_id = OBJECT_ID(N'sales.Orders')) AS FkCnt,
                (SELECT COUNT(*) FROM sys.views WHERE name = N'v_CustomerOrders') AS ViewCnt,
                (SELECT COUNT(*) FROM sys.procedures WHERE name = N'usp_GetCustomers') AS ProcCnt,
                (SELECT COUNT(*) FROM sys.synonyms WHERE name = N'CustSyn') AS SynCnt,
                (SELECT COUNT(*) FROM sys.sql_modules WHERE object_id = OBJECT_ID(N'sales.usp_GetCustomers')) AS ModCnt,
                (SELECT CAST(value AS NVARCHAR(100)) FROM sys.extended_properties WHERE major_id = OBJECT_ID(N'sales.Customers') AND name = N'MS_Description') AS ExtProp;",
            expected_rows: vec![vec!["1", "2", "3", "1", "1", "1", "1", "1", "1", "Customer master table"]],
        },
        Scenario {
            name: "catalog_full_information_schema_and_types",
            setup: "CREATE TABLE dbo.CatItem (Id INT PRIMARY KEY, Code NVARCHAR(30) NOT NULL, Price DECIMAL(10,2) NULL);\nGO\nCREATE VIEW dbo.v_CatItem AS SELECT Id, Code FROM dbo.CatItem;\nGO\nCREATE PROCEDURE dbo.usp_FindItem @Code NVARCHAR(30) AS BEGIN SELECT Id FROM dbo.CatItem WHERE Code = @Code; END;",
            query: "SELECT
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA = N'dbo' AND TABLE_NAME = N'CatItem' AND TABLE_TYPE = N'BASE TABLE') AS IsTbl,
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.VIEWS WHERE TABLE_SCHEMA = N'dbo' AND TABLE_NAME = N'v_CatItem') AS IsView,
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.ROUTINES WHERE ROUTINE_SCHEMA = N'dbo' AND ROUTINE_NAME = N'usp_FindItem' AND ROUTINE_TYPE = N'PROCEDURE') AS IsProc,
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.PARAMETERS WHERE SPECIFIC_SCHEMA = N'dbo' AND SPECIFIC_NAME = N'usp_FindItem' AND PARAMETER_NAME = N'@Code') AS HasParam,
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS WHERE TABLE_NAME = N'CatItem' AND CONSTRAINT_TYPE = N'PRIMARY KEY') AS HasPk,
                (SELECT COUNT(*) FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE WHERE TABLE_NAME = N'CatItem' AND COLUMN_NAME = N'Id') AS HasKcu,
                (SELECT COUNT(*) FROM sys.types WHERE name IN (N'int', N'nvarchar', N'xml', N'hierarchyid', N'sql_variant', N'geometry', N'geography')) AS TypeCnt;",
            expected_rows: vec![vec!["1", "1", "1", "1", "1", "1", "7"]],
        },
        Scenario {
            name: "catalog_full_extended_properties_and_sys_procs",
            setup: "CREATE TABLE dbo.DocTbl (Id INT PRIMARY KEY, Title NVARCHAR(50) NOT NULL);\nGO\nEXEC sp_addextendedproperty N'Description', N'Initial', N'SCHEMA', N'dbo', N'TABLE', N'DocTbl';\nGO\nEXEC sp_updateextendedproperty N'Description', N'Updated', N'SCHEMA', N'dbo', N'TABLE', N'DocTbl';",
            query: "SELECT CAST(value AS NVARCHAR(50)) FROM sys.extended_properties WHERE major_id = OBJECT_ID(N'dbo.DocTbl') AND name = N'Description';
                EXEC sp_dropextendedproperty N'Description', N'SCHEMA', N'dbo', N'TABLE', N'DocTbl';
                SELECT COUNT(*) FROM sys.extended_properties WHERE major_id = OBJECT_ID(N'dbo.DocTbl') AND name = N'Description';",
            expected_rows: vec![vec!["Updated"], vec!["0"]],
        },
        Scenario {
            name: "catalog_full_sp_pkeys_fkeys_columns",
            setup: "CREATE TABLE dbo.PkParent (Id INT NOT NULL PRIMARY KEY, Label NVARCHAR(20));\nGO\nCREATE TABLE dbo.FkChild (Id INT PRIMARY KEY, ParentId INT NOT NULL, CONSTRAINT FK_Child_Parent FOREIGN KEY (ParentId) REFERENCES dbo.PkParent(Id));",
            query: "SELECT c.name AS PK_COL, (SELECT OBJECT_NAME(fk.referenced_object_id) FROM sys.foreign_keys fk WHERE fk.parent_object_id = OBJECT_ID(N'dbo.FkChild')) AS REF_TBL FROM sys.indexes i JOIN sys.index_columns ic ON i.object_id = ic.object_id AND i.index_id = ic.index_id JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id WHERE i.object_id = OBJECT_ID(N'dbo.PkParent') AND i.is_primary_key = 1;",
            expected_rows: vec![vec!["Id", "PkParent"]],
        },
    ]
}
