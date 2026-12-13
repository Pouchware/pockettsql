use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "security_create_user_execute_as_revert",
            setup: "CREATE USER alice WITHOUT LOGIN;
                    CREATE USER bob WITHOUT LOGIN;",
            query: "SELECT USER_NAME();
                    EXECUTE AS USER = 'alice';
                    SELECT USER_NAME(), CURRENT_USER;
                    REVERT;
                    EXECUTE AS USER = 'bob';
                    SELECT USER_NAME();
                    REVERT;
                    SELECT USER_NAME();",
            expected_rows: vec![
                vec!["dbo"],
                vec!["alice", "alice"],
                vec!["bob"],
                vec!["dbo"],
            ],
        },
        Scenario {
            name: "security_roles_and_is_member",
            setup: "CREATE USER u_reader WITHOUT LOGIN;
                    CREATE ROLE analytics_role;
                    ALTER ROLE analytics_role ADD MEMBER u_reader;
                    ALTER ROLE db_datareader ADD MEMBER u_reader;",
            query: "EXECUTE AS USER = 'u_reader';
                    SELECT IS_MEMBER('analytics_role'), IS_MEMBER('db_datareader'), IS_MEMBER('db_owner'), IS_MEMBER('public');
                    REVERT;",
            expected_rows: vec![vec!["1", "1", "0", "1"]],
        },
        Scenario {
            name: "security_alter_role_drop_member",
            setup: "CREATE USER u_temp WITHOUT LOGIN;
                    CREATE ROLE temp_role;
                    ALTER ROLE temp_role ADD MEMBER u_temp;
                    ALTER ROLE temp_role DROP MEMBER u_temp;",
            query: "EXECUTE AS USER = 'u_temp';
                    SELECT IS_MEMBER('temp_role');
                    REVERT;",
            expected_rows: vec![vec!["0"]],
        },
        Scenario {
            name: "security_grant_and_deny_select",
            setup: "CREATE TABLE SecSecrets (Id INT PRIMARY KEY, SecretVal NVARCHAR(30));
                    INSERT INTO SecSecrets VALUES (1, N'topsecret');
                    CREATE USER u_ok WITHOUT LOGIN;
                    CREATE USER u_no WITHOUT LOGIN;
                    GRANT SELECT ON SecSecrets TO u_ok;
                    GRANT SELECT ON SecSecrets TO u_no;
                    DENY SELECT ON SecSecrets TO u_no;",
            query: "EXECUTE AS USER = 'u_ok';
                    SELECT SecretVal FROM SecSecrets;
                    REVERT;
                    BEGIN TRY
                        EXECUTE AS USER = 'u_no';
                        SELECT SecretVal FROM SecSecrets;
                        REVERT;
                    END TRY
                    BEGIN CATCH
                        REVERT;
                        SELECT ERROR_NUMBER();
                    END CATCH;",
            expected_rows: vec![vec!["topsecret"], vec!["229"]],
        },
        Scenario {
            name: "security_deny_overrides_role_grant",
            setup: "CREATE TABLE RoleData (Id INT PRIMARY KEY, Val INT);
                    INSERT INTO RoleData VALUES (1, 42);
                    CREATE USER u_mixed WITHOUT LOGIN;
                    CREATE ROLE readers_custom;
                    ALTER ROLE readers_custom ADD MEMBER u_mixed;
                    GRANT SELECT ON RoleData TO readers_custom;
                    DENY SELECT ON RoleData TO u_mixed;",
            query: "BEGIN TRY
                        EXECUTE AS USER = 'u_mixed';
                        SELECT Val FROM RoleData;
                        REVERT;
                    END TRY
                    BEGIN CATCH
                        REVERT;
                        SELECT ERROR_NUMBER();
                    END CATCH;",
            expected_rows: vec![vec!["229"]],
        },
        Scenario {
            name: "security_revoke_removes_permission",
            setup: "CREATE TABLE RevTable (Id INT PRIMARY KEY, V INT);
                    INSERT INTO RevTable VALUES (1, 9);
                    CREATE USER u_rev WITHOUT LOGIN;
                    GRANT SELECT ON RevTable TO u_rev;
                    REVOKE SELECT ON RevTable FROM u_rev;",
            query: "BEGIN TRY
                        EXECUTE AS USER = 'u_rev';
                        SELECT V FROM RevTable;
                        REVERT;
                    END TRY
                    BEGIN CATCH
                        REVERT;
                        SELECT ERROR_NUMBER();
                    END CATCH;",
            expected_rows: vec![vec!["229"]],
        },
        Scenario {
            name: "security_grant_insert_update_delete",
            setup: "CREATE TABLE MutTbl (Id INT PRIMARY KEY, V INT);
                    CREATE USER u_writer WITHOUT LOGIN;
                    GRANT SELECT, INSERT, UPDATE ON MutTbl TO u_writer;",
            query: "EXECUTE AS USER = 'u_writer';
                    INSERT INTO MutTbl VALUES (1, 10);
                    UPDATE MutTbl SET V = 20 WHERE Id = 1;
                    SELECT V FROM MutTbl;
                    REVERT;
                    BEGIN TRY
                        EXECUTE AS USER = 'u_writer';
                        DELETE FROM MutTbl WHERE Id = 1;
                        REVERT;
                    END TRY
                    BEGIN CATCH
                        REVERT;
                        SELECT ERROR_NUMBER();
                    END CATCH;",
            expected_rows: vec![vec!["20"], vec!["229"]],
        },
        Scenario {
            name: "security_grant_execute_stored_proc",
            setup: "CREATE TABLE ProcBox (V INT);
                    INSERT INTO ProcBox VALUES (77);
                    GO
                    CREATE PROCEDURE dbo.usp_ReadBox AS BEGIN SELECT V FROM dbo.ProcBox; END;
                    GO
                    CREATE USER u_exec WITHOUT LOGIN;
                    CREATE USER u_noexec WITHOUT LOGIN;
                    GRANT SELECT ON dbo.ProcBox TO u_exec;
                    GRANT EXECUTE ON dbo.usp_ReadBox TO u_exec;",
            query: "EXECUTE AS USER = 'u_exec';
                    EXEC dbo.usp_ReadBox;
                    REVERT;
                    BEGIN TRY
                        EXECUTE AS USER = 'u_noexec';
                        EXEC dbo.usp_ReadBox;
                        REVERT;
                    END TRY
                    BEGIN CATCH
                        REVERT;
                        SELECT ERROR_NUMBER();
                    END CATCH;",
            expected_rows: vec![vec!["77"], vec!["229"]],
        },
        Scenario {
            name: "security_has_perms_by_name",
            setup: "CREATE TABLE PermObj (Id INT PRIMARY KEY);
                    CREATE USER u_perm WITHOUT LOGIN;
                    GRANT SELECT ON dbo.PermObj TO u_perm;",
            query: "EXECUTE AS USER = 'u_perm';
                    SELECT HAS_PERMS_BY_NAME('dbo.PermObj', 'OBJECT', 'SELECT'),
                           HAS_PERMS_BY_NAME('dbo.PermObj', 'OBJECT', 'DELETE');
                    REVERT;",
            expected_rows: vec![vec!["1", "0"]],
        },
        Scenario {
            name: "security_is_srvrolemember_dbo_vs_user",
            setup: "CREATE USER u_low WITHOUT LOGIN;",
            query: "SELECT IS_SRVROLEMEMBER('sysadmin');
                    EXECUTE AS USER = 'u_low';
                    SELECT IS_SRVROLEMEMBER('sysadmin');
                    REVERT;",
            expected_rows: vec![vec!["1"], vec!["0"]],
        },
        Scenario {
            name: "ddm_default_email_partial_masked_for_user",
            setup: "CREATE TABLE CustomersMasked (
                        Id INT PRIMARY KEY,
                        FullName NVARCHAR(50) MASKED WITH (FUNCTION = 'default()') NOT NULL,
                        Email NVARCHAR(100) MASKED WITH (FUNCTION = 'email()') NOT NULL,
                        Phone NVARCHAR(20) MASKED WITH (FUNCTION = 'partial(2, \"-XXX-\", 2)') NOT NULL,
                        Score INT MASKED WITH (FUNCTION = 'default()') NOT NULL
                    );
                    INSERT INTO CustomersMasked VALUES (1, N'Ahmet Yilmaz', N'ahmet@example.com', N'5551234', 950);
                    CREATE USER u_masked WITHOUT LOGIN;
                    GRANT SELECT ON CustomersMasked TO u_masked;",
            query: "SELECT FullName, Email, Phone, Score FROM CustomersMasked;
                    EXECUTE AS USER = 'u_masked';
                    SELECT FullName, Email, Phone, Score FROM CustomersMasked;
                    REVERT;",
            expected_rows: vec![
                vec!["Ahmet Yilmaz", "ahmet@example.com", "5551234", "950"],
                vec!["xxxx", "aXXX@XXXX.com", "55-XXX-34", "0"],
            ],
        },
        Scenario {
            name: "ddm_grant_unmask_and_revoke_unmask",
            setup: "CREATE TABLE StaffMask (Id INT PRIMARY KEY, Code NVARCHAR(30) MASKED WITH (FUNCTION = 'default()') NOT NULL);
                    INSERT INTO StaffMask VALUES (1, N'SECRET-99');
                    CREATE USER u_unmask WITHOUT LOGIN;
                    GRANT SELECT ON StaffMask TO u_unmask;
                    GRANT UNMASK TO u_unmask;",
            query: "EXECUTE AS USER = 'u_unmask';
                    SELECT Code FROM StaffMask;
                    REVERT;
                    REVOKE UNMASK FROM u_unmask;
                    EXECUTE AS USER = 'u_unmask';
                    SELECT Code FROM StaffMask;
                    REVERT;",
            expected_rows: vec![vec!["SECRET-99"], vec!["xxxx"]],
        },
        Scenario {
            name: "ddm_where_predicate_sees_real_values",
            setup: "CREATE TABLE EmailMask (Id INT PRIMARY KEY, Email NVARCHAR(80) MASKED WITH (FUNCTION = 'email()') NOT NULL);
                    INSERT INTO EmailMask VALUES (1, N'zeynep@corp.io'), (2, N'ali@corp.io');
                    CREATE USER u_filt WITHOUT LOGIN;
                    GRANT SELECT ON EmailMask TO u_filt;",
            query: "EXECUTE AS USER = 'u_filt';
                    SELECT Id, Email FROM EmailMask WHERE Email = N'ali@corp.io';
                    REVERT;",
            expected_rows: vec![vec!["2", "aXXX@XXXX.com"]],
        },
        Scenario {
            name: "ddm_alter_column_add_and_drop_masked",
            setup: "CREATE TABLE DynMask (Id INT PRIMARY KEY, Tag NVARCHAR(30) NOT NULL);
                    INSERT INTO DynMask VALUES (1, N'HiddenValue');
                    ALTER TABLE DynMask ALTER COLUMN Tag ADD MASKED WITH (FUNCTION = 'partial(1, \"***\", 1)');
                    CREATE USER u_dyn WITHOUT LOGIN;
                    GRANT SELECT ON DynMask TO u_dyn;",
            query: "EXECUTE AS USER = 'u_dyn';
                    SELECT Tag FROM DynMask;
                    REVERT;
                    ALTER TABLE DynMask ALTER COLUMN Tag DROP MASKED;
                    EXECUTE AS USER = 'u_dyn';
                    SELECT Tag FROM DynMask;
                    REVERT;",
            expected_rows: vec![vec!["H***e"], vec!["HiddenValue"]],
        },
        Scenario {
            name: "ddm_random_numeric_in_range",
            setup: "CREATE TABLE SalMask (Id INT PRIMARY KEY, Bonus INT MASKED WITH (FUNCTION = 'random(5, 5)') NOT NULL);
                    INSERT INTO SalMask VALUES (1, 9999);
                    CREATE USER u_rand WITHOUT LOGIN;
                    GRANT SELECT ON SalMask TO u_rand;",
            query: "EXECUTE AS USER = 'u_rand';
                    SELECT Bonus FROM SalMask;
                    REVERT;",
            expected_rows: vec![vec!["5"]],
        },
        Scenario {
            name: "rls_filter_predicate_select",
            setup: "CREATE TABLE TenantSales (Id INT PRIMARY KEY, Tenant NVARCHAR(30) NOT NULL, Amount INT NOT NULL);
                    INSERT INTO TenantSales VALUES (1, N'u_a', 100), (2, N'u_b', 200), (3, N'u_a', 300);
                    CREATE USER u_a WITHOUT LOGIN;
                    CREATE USER u_b WITHOUT LOGIN;
                    GRANT SELECT ON TenantSales TO u_a;
                    GRANT SELECT ON TenantSales TO u_b;
                    GO
                    CREATE FUNCTION dbo.fn_sales_rls(@t NVARCHAR(30))
                    RETURNS TABLE
                    WITH SCHEMABINDING
                    AS RETURN SELECT 1 AS fn_res WHERE @t = USER_NAME() OR USER_NAME() = N'dbo';
                    GO
                    CREATE SECURITY POLICY dbo.SalesPolicy
                    ADD FILTER PREDICATE dbo.fn_sales_rls(Tenant) ON dbo.TenantSales
                    WITH (STATE = ON);",
            query: "SELECT COUNT(*), SUM(Amount) FROM dbo.TenantSales;
                    EXECUTE AS USER = 'u_a';
                    SELECT COUNT(*), SUM(Amount) FROM dbo.TenantSales;
                    REVERT;
                    EXECUTE AS USER = 'u_b';
                    SELECT COUNT(*), SUM(Amount) FROM dbo.TenantSales;
                    REVERT;",
            expected_rows: vec![vec!["3", "600"], vec!["2", "400"], vec!["1", "200"]],
        },
        Scenario {
            name: "rls_filter_predicate_protects_update_and_delete",
            setup: "CREATE TABLE RlsDocs (Id INT PRIMARY KEY, Owner NVARCHAR(30) NOT NULL, Val INT NOT NULL);
                    INSERT INTO RlsDocs VALUES (1, N'u_own', 10), (2, N'other', 10);
                    CREATE USER u_own WITHOUT LOGIN;
                    GRANT SELECT, UPDATE, DELETE ON RlsDocs TO u_own;
                    GO
                    CREATE FUNCTION dbo.fn_doc_rls(@o NVARCHAR(30))
                    RETURNS TABLE
                    WITH SCHEMABINDING
                    AS RETURN SELECT 1 AS fn_res WHERE @o = USER_NAME() OR USER_NAME() = N'dbo';
                    GO
                    CREATE SECURITY POLICY dbo.DocPolicy
                    ADD FILTER PREDICATE dbo.fn_doc_rls(Owner) ON dbo.RlsDocs
                    WITH (STATE = ON);",
            query: "EXECUTE AS USER = 'u_own';
                    UPDATE dbo.RlsDocs SET Val = 99;
                    DELETE FROM dbo.RlsDocs;
                    REVERT;
                    SELECT Id, Val FROM dbo.RlsDocs ORDER BY Id;",
            expected_rows: vec![vec!["2", "10"]],
        },
        Scenario {
            name: "rls_drop_security_policy_restores_all_rows",
            setup: "CREATE TABLE RlsDrop (Id INT PRIMARY KEY, Owner NVARCHAR(30) NOT NULL);
                    INSERT INTO RlsDrop VALUES (1, N'u_one'), (2, N'u_two');
                    CREATE USER u_one WITHOUT LOGIN;
                    GRANT SELECT ON RlsDrop TO u_one;
                    GO
                    CREATE FUNCTION dbo.fn_rls_drop(@o NVARCHAR(30))
                    RETURNS TABLE
                    WITH SCHEMABINDING
                    AS RETURN SELECT 1 AS fn_res WHERE @o = USER_NAME() OR USER_NAME() = N'dbo';
                    GO
                    CREATE SECURITY POLICY dbo.DropPol
                    ADD FILTER PREDICATE dbo.fn_rls_drop(Owner) ON dbo.RlsDrop
                    WITH (STATE = ON);",
            query: "EXECUTE AS USER = 'u_one';
                    SELECT COUNT(*) FROM dbo.RlsDrop;
                    REVERT;
                    DROP SECURITY POLICY dbo.DropPol;
                    EXECUTE AS USER = 'u_one';
                    SELECT COUNT(*) FROM dbo.RlsDrop;
                    REVERT;",
            expected_rows: vec![vec!["1"], vec!["2"]],
        },
        Scenario {
            name: "security_drop_user_and_drop_role",
            setup: "CREATE USER u_ephemeral WITHOUT LOGIN;
                    CREATE ROLE r_ephemeral;",
            query: "SELECT COUNT(*) FROM sys.database_principals WHERE name IN (N'u_ephemeral', N'r_ephemeral');
                    DROP USER u_ephemeral;
                    DROP ROLE r_ephemeral;
                    SELECT COUNT(*) FROM sys.database_principals WHERE name IN (N'u_ephemeral', N'r_ephemeral');",
            expected_rows: vec![vec!["2"], vec!["0"]],
        },
        Scenario {
            name: "security_ddm_and_rls_combined",
            setup: "CREATE TABLE MultiTenantSecret (
                        Id INT PRIMARY KEY,
                        Tenant NVARCHAR(30) NOT NULL,
                        ApiKey NVARCHAR(40) MASKED WITH (FUNCTION = 'partial(2, \"****\", 2)') NOT NULL
                    );
                    INSERT INTO MultiTenantSecret VALUES (1, N'u_mt', N'sk-live-99'), (2, N'other', N'sk-other-88');
                    CREATE USER u_mt WITHOUT LOGIN;
                    GRANT SELECT ON MultiTenantSecret TO u_mt;
                    GO
                    CREATE FUNCTION dbo.fn_mt(@t NVARCHAR(30))
                    RETURNS TABLE
                    WITH SCHEMABINDING
                    AS RETURN SELECT 1 AS fn_res WHERE @t = USER_NAME() OR USER_NAME() = N'dbo';
                    GO
                    CREATE SECURITY POLICY dbo.MtPol
                    ADD FILTER PREDICATE dbo.fn_mt(Tenant) ON dbo.MultiTenantSecret
                    WITH (STATE = ON);",
            query: "EXECUTE AS USER = 'u_mt';
                    SELECT Id, ApiKey FROM dbo.MultiTenantSecret;
                    REVERT;",
            expected_rows: vec![vec!["1", "sk****99"]],
        },
    ]
}
