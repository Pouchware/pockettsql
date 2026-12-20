use super::Scenario;

pub fn scenarios(profile: pockettsql_types::SqlServerVersion) -> Vec<Scenario> {
    // Independent fixture values, never call the implementation under test.
    // https://learn.microsoft.com/sql/t-sql/functions/serverproperty-transact-sql
    use pockettsql_types::SqlServerVersion::*;
    let (major, edition) = match profile {
        Sql2016 => ("13", "3"),
        Sql2017 => ("14", "3"),
        Sql2019 => ("15", "3"),
        Sql2022 => ("16", "3"),
        Sql2025 => ("17", "3"),
        AzureSql => ("12", "5"),
    };
    vec![
        Scenario {
            name: "tooling_serverproperty_major_edition_collation",
            setup: "",
            query: "SELECT CAST(SERVERPROPERTY('ProductMajorVersion') AS NVARCHAR(10)),
                           CAST(SERVERPROPERTY('EngineEdition') AS INT),
                           CAST(SERVERPROPERTY('Collation') AS NVARCHAR(60)),
                           CAST(SERVERPROPERTY('CollationID') AS INT),
                           CAST(SERVERPROPERTY('ComparisonStyle') AS INT),
                           CAST(SERVERPROPERTY('SqlSortOrder') AS INT)",
            expected_rows: vec![vec![
                major,
                edition,
                "SQL_Latin1_General_CP1_CI_AS",
                "872468488",
                "196609",
                "52",
            ]],
        },
        Scenario {
            name: "tooling_serverproperty_flags_and_instance",
            setup: "",
            query: "SELECT CAST(SERVERPROPERTY('IsIntegratedSecurityOnly') AS INT),
                           CAST(SERVERPROPERTY('IsHadrEnabled') AS INT),
                           CAST(SERVERPROPERTY('IsLocalDB') AS INT),
                           SERVERPROPERTY('InstanceName')",
            expected_rows: vec![vec!["0", "0", "0", "NULL"]],
        },
        Scenario {
            name: "tooling_databasepropertyex_master",
            setup: "",
            query: "SELECT CAST(DATABASEPROPERTYEX(N'master', 'Collation') AS NVARCHAR(60)),
                           CAST(DATABASEPROPERTYEX(N'master', 'Status') AS NVARCHAR(20)),
                           CAST(DATABASEPROPERTYEX(N'master', 'Updateability') AS NVARCHAR(20)),
                           CAST(DATABASEPROPERTYEX(N'master', 'UserAccess') AS NVARCHAR(20)),
                           CAST(DATABASEPROPERTYEX(N'master', 'Recovery') AS NVARCHAR(20)),
                           CAST(DATABASEPROPERTYEX(N'master', 'IsAutoShrink') AS INT)",
            expected_rows: vec![vec![
                "SQL_Latin1_General_CP1_CI_AS",
                "ONLINE",
                "READ_WRITE",
                "MULTI_USER",
                "SIMPLE",
                "0",
            ]],
        },
        Scenario {
            name: "tooling_databasepropertyex_options",
            setup: "",
            query: "SELECT CAST(DATABASEPROPERTYEX(DB_NAME(), 'IsAnsiNullsEnabled') AS INT),
                           CAST(DATABASEPROPERTYEX(DB_NAME(), 'IsQuotedIdentifiersEnabled') AS INT),
                           CAST(DATABASEPROPERTYEX(DB_NAME(), 'SQLSortOrder') AS INT)",
            expected_rows: vec![vec!["0", "0", "52"]],
        },
        Scenario {
            name: "tooling_objectproperty_table_and_constraints",
            setup: "CREATE TABLE PropParent (Id INT IDENTITY(1,1) PRIMARY KEY, Name NVARCHAR(40));
                    CREATE TABLE PropChild (Id INT PRIMARY KEY, ParentId INT NOT NULL FOREIGN KEY REFERENCES PropParent(Id), Code INT);
                    CREATE INDEX IX_PropChild_Code ON PropChild(Code);",
            query: "SELECT OBJECTPROPERTY(OBJECT_ID(N'dbo.PropParent'), 'IsUserTable'),
                           OBJECTPROPERTY(OBJECT_ID(N'dbo.PropParent'), 'TableHasPrimaryKey'),
                           OBJECTPROPERTY(OBJECT_ID(N'dbo.PropParent'), 'TableHasIdentity'),
                           OBJECTPROPERTY(OBJECT_ID(N'dbo.PropChild'), 'TableHasForeignKey'),
                           OBJECTPROPERTY(OBJECT_ID(N'dbo.PropChild'), 'TableHasIndex'),
                           OBJECTPROPERTY(OBJECT_ID(N'dbo.PropParent'), 'IsMSShipped')",
            expected_rows: vec![vec!["1", "1", "1", "1", "1", "0"]],
        },
        Scenario {
            name: "tooling_objectproperty_views_procs_funcs",
            setup: "CREATE TABLE PropBase (Id INT PRIMARY KEY);
                    GO
                    CREATE VIEW dbo.v_Prop AS SELECT Id FROM dbo.PropBase;
                    GO
                    CREATE PROCEDURE dbo.usp_Prop AS BEGIN SELECT 1; END;
                    GO
                    CREATE FUNCTION dbo.fn_PropScalar() RETURNS INT AS BEGIN RETURN 1; END;
                    GO
                    CREATE FUNCTION dbo.fn_PropInline() RETURNS TABLE AS RETURN (SELECT Id FROM dbo.PropBase);",
            query: "SELECT OBJECTPROPERTY(OBJECT_ID(N'dbo.v_Prop'), 'IsView'),
                           OBJECTPROPERTY(OBJECT_ID(N'dbo.usp_Prop'), 'IsProcedure'),
                           OBJECTPROPERTY(OBJECT_ID(N'dbo.fn_PropScalar'), 'IsScalarFunction'),
                           OBJECTPROPERTY(OBJECT_ID(N'dbo.fn_PropInline'), 'IsInlineFunction'),
                           OBJECTPROPERTY(OBJECT_ID(N'dbo.fn_PropInline'), 'IsTableFunction')",
            expected_rows: vec![vec!["1", "1", "1", "1", "1"]],
        },
        Scenario {
            name: "tooling_objectpropertyex_basetype_and_missing",
            setup: "CREATE TABLE ExTbl (Id INT PRIMARY KEY);
                    GO
                    CREATE VIEW dbo.v_Ex AS SELECT Id FROM dbo.ExTbl;",
            query: "SELECT RTRIM(CAST(OBJECTPROPERTYEX(OBJECT_ID(N'dbo.ExTbl'), 'BaseType') AS NVARCHAR(10))),
                           RTRIM(CAST(OBJECTPROPERTYEX(OBJECT_ID(N'dbo.v_Ex'), 'BaseType') AS NVARCHAR(10))),
                           OBJECTPROPERTY(99999999, 'IsUserTable')",
            expected_rows: vec![vec!["U", "V", "NULL"]],
        },
        Scenario {
            name: "tooling_indexproperty_unique_and_indexid",
            setup: "CREATE TABLE IdxPropTbl (Id INT PRIMARY KEY, Email NVARCHAR(50) NOT NULL, Note NVARCHAR(20));
                    CREATE UNIQUE INDEX UQ_IdxProp_Email ON IdxPropTbl(Email);
                    CREATE INDEX IX_IdxProp_Note ON IdxPropTbl(Note);",
            query: "SELECT INDEXPROPERTY(OBJECT_ID(N'dbo.IdxPropTbl'), N'UQ_IdxProp_Email', 'IsUnique'),
                           INDEXPROPERTY(OBJECT_ID(N'dbo.IdxPropTbl'), N'IX_IdxProp_Note', 'IsUnique'),
                           INDEXPROPERTY(OBJECT_ID(N'dbo.IdxPropTbl'), N'IX_IdxProp_Note', 'IsDisabled')",
            expected_rows: vec![vec!["1", "0", "0"]],
        },
        Scenario {
            name: "tooling_object_id_bracketed_names",
            setup: "CREATE SCHEMA custom;\nGO\nCREATE TABLE custom.[BracketedTbl] (Id INT PRIMARY KEY);",
            query: "SELECT CASE WHEN OBJECT_ID(N'[custom].[BracketedTbl]') IS NOT NULL THEN 1 ELSE 0 END,
                           OBJECT_NAME(OBJECT_ID(N'[custom].[BracketedTbl]'))",
            expected_rows: vec![vec!["1", "BracketedTbl"]],
        },
        Scenario {
            name: "tooling_sys_database_principals",
            setup: "CREATE USER inv_u WITHOUT LOGIN; CREATE ROLE inv_r;",
            query: "SELECT type FROM sys.database_principals WHERE name = N'inv_u';
                    SELECT type FROM sys.database_principals WHERE name = N'inv_r';",
            expected_rows: vec![vec!["S"], vec!["R"]],
        },
        Scenario {
            name: "tooling_sys_database_role_members",
            setup: "CREATE USER rm_u WITHOUT LOGIN; CREATE ROLE rm_r; ALTER ROLE rm_r ADD MEMBER rm_u;",
            query: "SELECT r.name, m.name
                    FROM sys.database_role_members drm
                    JOIN sys.database_principals r ON r.principal_id = drm.role_principal_id
                    JOIN sys.database_principals m ON m.principal_id = drm.member_principal_id
                    WHERE m.name = N'rm_u'",
            expected_rows: vec![vec!["rm_r", "rm_u"]],
        },
        Scenario {
            name: "tooling_sys_database_permissions",
            setup: "CREATE TABLE PermInspect (Id INT PRIMARY KEY);
                    CREATE USER pi_u WITHOUT LOGIN;
                    GRANT SELECT ON dbo.PermInspect TO pi_u;
                    DENY DELETE ON dbo.PermInspect TO pi_u;",
            query: "SELECT permission_name, state
                    FROM sys.database_permissions
                    WHERE major_id = OBJECT_ID(N'dbo.PermInspect')
                    ORDER BY permission_name;",
            expected_rows: vec![vec!["DELETE", "D"], vec!["SELECT", "G"]],
        },
        Scenario {
            name: "tooling_sys_masked_columns",
            setup: "CREATE TABLE MaskInspect (
                        Id INT PRIMARY KEY,
                        Email NVARCHAR(80) MASKED WITH (FUNCTION = 'email()') NULL,
                        Plain NVARCHAR(20) NULL
                    );",
            query: "SELECT name, is_masked
                    FROM sys.masked_columns
                    WHERE object_id = OBJECT_ID(N'dbo.MaskInspect') AND is_masked = 1;",
            expected_rows: vec![vec!["Email", "1"]],
        },
        Scenario {
            name: "tooling_sys_security_policies_and_predicates",
            setup: "CREATE TABLE PolInspect (Id INT PRIMARY KEY, Tenant NVARCHAR(20));
                    GO
                    CREATE FUNCTION dbo.fn_pol_in(@t NVARCHAR(20)) RETURNS TABLE WITH SCHEMABINDING AS RETURN SELECT 1 AS ok WHERE @t = N'a';
                    GO
                    CREATE SECURITY POLICY dbo.InspectPol ADD FILTER PREDICATE dbo.fn_pol_in(Tenant) ON dbo.PolInspect WITH (STATE = ON);",
            query: "SELECT name, is_enabled FROM sys.security_policies WHERE name = N'InspectPol';
                    SELECT predicate_type_desc FROM sys.security_predicates WHERE target_object_id = OBJECT_ID(N'dbo.PolInspect');",
            expected_rows: vec![vec!["InspectPol", "1"], vec!["FILTER"]],
        },
        Scenario {
            name: "tooling_sys_configurations_and_filegroups",
            setup: "",
            query: "SELECT CASE WHEN COUNT(*) >= 1 THEN 1 ELSE 0 END FROM sys.configurations;
                    SELECT COUNT(*) FROM sys.filegroups WHERE is_default = 1;",
            expected_rows: vec![vec!["1"], vec!["1"]],
        },
        Scenario {
            name: "tooling_sys_dm_exec_sessions_self",
            setup: "",
            query: "SELECT CASE WHEN COUNT(*) >= 1 THEN 1 ELSE 0 END FROM sys.dm_exec_sessions;",
            expected_rows: vec![vec!["1"]],
        },
        Scenario {
            name: "tooling_col_length_and_columnproperty",
            setup: "CREATE TABLE ColMetaTbl (Id INT IDENTITY(1,1) PRIMARY KEY, Title NVARCHAR(50) NULL);",
            query: "SELECT COL_LENGTH(N'dbo.ColMetaTbl', N'Title'),
                           COLUMNPROPERTY(OBJECT_ID(N'dbo.ColMetaTbl'), N'Id', 'IsIdentity'),
                           COLUMNPROPERTY(OBJECT_ID(N'dbo.ColMetaTbl'), N'Title', 'AllowsNull'),
                           COLUMNPROPERTY(OBJECT_ID(N'dbo.ColMetaTbl'), N'Title', 'CharMaxLen')",
            expected_rows: vec![vec!["100", "1", "1", "50"]],
        },
        Scenario {
            name: "tooling_db_id_and_schema_id",
            setup: "CREATE SCHEMA tool_sch;",
            query: "SELECT CASE WHEN DB_ID() IS NOT NULL THEN 1 ELSE 0 END,
                           CASE WHEN DB_ID(N'master') IS NOT NULL THEN 1 ELSE 0 END,
                           DB_ID(N'nonexistent_db_999'),
                           CASE WHEN SCHEMA_ID(N'tool_sch') IS NOT NULL THEN 1 ELSE 0 END",
            expected_rows: vec![vec!["1", "1", "NULL", "1"]],
        },
        Scenario {
            name: "tooling_object_definition_view_proc",
            setup: "CREATE PROCEDURE dbo.usp_DefTest AS BEGIN SELECT 123 AS Val; END;",
            query: "SELECT CASE WHEN OBJECT_DEFINITION(OBJECT_ID(N'dbo.usp_DefTest')) LIKE N'%123%' THEN 1 ELSE 0 END",
            expected_rows: vec![vec!["1"]],
        },
        Scenario {
            name: "tooling_information_schema_columns_prec_scale",
            setup: "CREATE TABLE PrecisionTbl (Id INT PRIMARY KEY, Rate DECIMAL(10, 4) NOT NULL, Code NVARCHAR(12) NULL);",
            query: "SELECT DATA_TYPE, NUMERIC_PRECISION, NUMERIC_SCALE
                    FROM INFORMATION_SCHEMA.COLUMNS
                    WHERE TABLE_NAME = N'PrecisionTbl' AND COLUMN_NAME = N'Rate'",
            expected_rows: vec![vec!["decimal", "10", "4"]],
        },
    ]
}
