pub mod ast;
pub mod date_parts;
pub mod definition;
pub mod lexer;
pub mod parser;
mod relations;
mod sequence_use;
mod variables;

pub use ast::*;
pub use lexer::{Span, Token, TokenKind, tokenize, tokenize_with_options};
pub mod dependencies;
pub use relations::{ReadQuery, ReadScope, ReadTable, Reads};
pub use sequence_use::sequence_error;
pub use variables::Variables;
pub use parser::{batch_errors, parse_batch, parse_batches, parse_batches_with_options, parse_object_name};

#[cfg(test)]
mod tests {
    #[test]
    fn parameter_direction_belongs_to_signatures_only() {
        let params = super::parser::parse_parameter_list(
            "@input int, @a varchar(20) OUT, @b decimal(10,2) OUTPUT",
        ).unwrap();
        assert_eq!(params.iter().map(|p| p.is_output).collect::<Vec<_>>(), [false, true, true]);
        assert!(super::parser::parse_parameter_list("@a int; SELECT 1").is_err());
        assert!(super::parse_batch("DECLARE @a int OUTPUT").is_err());
    }

    #[test]
    fn persisted_object_names_round_trip_without_losing_parts() {
        for text in ["[dbo.Target]", "db..t", "dbo.[x]]y]", "[a.b].[ c ].[d]]e.f]", "[server].[db].[schema].[table]"] {
            let name = super::parse_object_name(text).unwrap();
            assert_eq!(super::parse_object_name(&name.quoted()).unwrap(), name);
        }
        assert!(super::parse_object_name("dbo.t extra").is_err());
        assert!(super::parse_object_name("dbo.t; SELECT 1").is_err());
    }

    use super::*;
    use pockettsql_types::SqlType;

    #[test]
    fn parse_select_top_offset_and_aliases() {
        let sql = r#"
            SELECT TOP (10) Id, SumVal = 1 + 2, Name AS UserName, 'ok' Status
            FROM [dbo].[Users] u WITH (NOLOCK)
            INNER JOIN [Orders] o ON o.UserId = u.Id
            WHERE u.Name = N'ilyas' AND u.Active = 1
            ORDER BY u.Id DESC
            OFFSET 5 ROWS FETCH NEXT 10 ROWS ONLY
        "#;
        let batch = parse_batch(sql).unwrap();
        assert_eq!(batch.statements.len(), 1);
        let Stmt::Select(sel) = &batch.statements[0] else {
            panic!("expected select");
        };
        assert_eq!(sel.order_by.len(), 1);
        assert!(!sel.order_by[0].asc);
        assert!(sel.offset.is_some());
        assert!(sel.fetch.is_some());
    }

    #[test]
    fn parse_ddl_and_dml_output() {
        let sql = r#"
            CREATE DATABASE TestApp
            GO
            USE TestApp
            CREATE TABLE dbo.Users (
                Id INT IDENTITY(1,1) PRIMARY KEY,
                ExternalId UNIQUEIDENTIFIER NOT NULL,
                Name NVARCHAR(100) NOT NULL,
                Balance DECIMAL(18,2) NOT NULL DEFAULT (0.00),
                Active BIT NOT NULL
            )
            INSERT INTO Users (ExternalId, Name, Balance, Active)
            OUTPUT INSERTED.Id, INSERTED.Name
            VALUES (NEWID(), N'İlyas', 123.45, 1)
        "#;
        let batches = parse_batches(sql).unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[1].statements.len(), 3);
        match &batches[1].statements[1] {
            Stmt::CreateTable(ct) => {
                assert_eq!(ct.columns.len(), 5);
                assert_eq!(ct.columns[0].identity, Some((1, 1)));
                assert_eq!(
                    ct.columns[3].sql_type,
                    SqlType::Decimal {
                        precision: 18,
                        scale: 2
                    }
                );
            }
            _ => panic!("expected create table"),
        }
    }

    #[test]
    fn parse_procedural_without_semicolons_and_try_catch() {
        let sql = r#"
            DECLARE @x INT = 1, @msg NVARCHAR(50)
            WHILE @x <= 3
            BEGIN
                SET @x += 1
            END
            IF @x > 3
                SELECT @msg = N'done'
            ELSE
                SET @msg = N'other'
            BEGIN TRY
                EXEC sp_executesql N'SELECT @v', N'@v INT', @v = @x
            END TRY
            BEGIN CATCH
                THROW
            END CATCH
        "#;
        let batch = parse_batch(sql).unwrap();
        assert_eq!(batch.statements.len(), 4);
        assert!(matches!(batch.statements[0], Stmt::Declare(_)));
        assert!(matches!(batch.statements[1], Stmt::While { .. }));
        assert!(matches!(batch.statements[2], Stmt::If { .. }));
        assert!(matches!(batch.statements[3], Stmt::TryCatch { .. }));
    }

    #[test]
    fn nested_comments_brackets_and_error_line() {
        let sql = "/* outer /* nested */ outer */\nSELECT [a]]b] FROM [tbl]\nSELECT FROM";
        let err = parse_batch(sql).unwrap_err();
        assert_eq!(err.number, 156);
        assert!(err.message.contains("Incorrect syntax near the keyword 'FROM'."));
        assert_eq!(err.line, 3);
    }

    #[test]
    fn parse_v02_proc_view_merge_table_var_and_openjson() {
        let sql = r#"
            CREATE OR ALTER VIEW dbo.ActiveUsers AS
            SELECT Id, Name FROM dbo.Users WHERE Active = 1
            GO
            CREATE OR ALTER PROCEDURE dbo.AddUser
                @Name NVARCHAR(100),
                @NewId INT OUTPUT
            AS
            BEGIN
                INSERT INTO dbo.Users (Name) VALUES (@Name)
                SET @NewId = 1
                RETURN 0
            END
            GO
            DECLARE @t TABLE (Id INT PRIMARY KEY, Tag NVARCHAR(50))
            SELECT Id, Name INTO #tmp FROM dbo.Users
            MERGE INTO dbo.Users AS t
            USING (VALUES (1, N'A'), (2, N'B')) AS s(Id, Name)
            ON t.Id = s.Id
            WHEN MATCHED THEN UPDATE SET t.Name = s.Name
            WHEN NOT MATCHED THEN INSERT (Id, Name) VALUES (s.Id, s.Name)
            OUTPUT $action, INSERTED.Id;
            SELECT STRING_AGG(Name, N', ') WITHIN GROUP (ORDER BY Name DESC) FROM dbo.Users
            SELECT j.KeyName FROM dbo.Payloads p CROSS APPLY OPENJSON(p.JsonCol) WITH (KeyName NVARCHAR(50) '$.k') j
        "#;
        let batches = parse_batches(sql).unwrap();
        assert_eq!(batches.len(), 3);
        assert!(matches!(batches[0].statements[0], Stmt::CreateView(_)));
        assert!(matches!(batches[1].statements[0], Stmt::CreateProcedure(_)));
        assert!(matches!(batches[2].statements[0], Stmt::DeclareTable { .. }));
        assert!(matches!(batches[2].statements[2], Stmt::Merge(_)));
    }

    #[test]
    fn parse_select_assign_with_top_distinct_and_cte() {
        let b1 = parse_batch(
            "SELECT TOP (2) @InUseBy = [CreatedUser_Id] FROM [KScreenDesignInUseData] WHERE [KScreenDesign_Id] = @p0",
        )
        .unwrap();
        match &b1.statements[0] {
            Stmt::SelectAssign(sa) => {
                assert!(sa.top.is_some());
                assert!(!sa.distinct);
                assert_eq!(sa.assignments.len(), 1);
                assert_eq!(sa.assignments[0].0, "InUseBy");
            }
            other => panic!("expected SelectAssign, got {other:?}"),
        }

        let b2 = parse_batch(
            "SELECT DISTINCT TOP 1 @a = x, @b += y FROM t ORDER BY x DESC",
        )
        .unwrap();
        match &b2.statements[0] {
            Stmt::SelectAssign(sa) => {
                assert!(sa.distinct);
                assert!(sa.top.is_some());
                assert_eq!(sa.assignments.len(), 2);
            }
            other => panic!("expected SelectAssign, got {other:?}"),
        }

        let b3 = parse_batch(
            "WITH cte AS (SELECT 1 AS v) SELECT TOP (1) @x = v FROM cte",
        )
        .unwrap();
        match &b3.statements[0] {
            Stmt::SelectAssign(sa) => {
                assert_eq!(sa.ctes.len(), 1);
                assert!(sa.top.is_some());
            }
            other => panic!("expected SelectAssign, got {other:?}"),
        }

        let b4 = parse_batch(
            "SELECT TOP (2) [CreatedUser_Id] FROM [KScreenDesignInUseData]",
        )
        .unwrap();
        assert!(matches!(b4.statements[0], Stmt::Select(_)));
    }

    #[test]
    fn v050_cursor_read_only_unicode_nbsp_and_create_function_variants() {
        // 1. Cursor FOR READ ONLY and FOR UPDATE OF
        let c1 = parse_batch(
            "DECLARE c1 CURSOR LOCAL FOR SELECT 1 FROM syscomments FOR READ ONLY;
             DECLARE c2 CURSOR FOR SELECT a FROM t FOR UPDATE OF a, b;",
        )
        .unwrap();
        assert!(matches!(c1.statements[0], Stmt::DeclareCursor { .. }));
        assert!(matches!(c1.statements[1], Stmt::DeclareCursor { .. }));

        // 2. Quoted string alias `SELECT 'count'=COUNT(*) ...`
        let s1 = parse_batch("SELECT 'count'=COUNT(*) FROM dbo.t;").unwrap();
        match &s1.statements[0] {
            Stmt::Select(sel) => {
                if let ast::SetExpr::Query(spec) = &sel.body {
                    assert!(matches!(
                        &spec.projection[0],
                        ast::SelectItem::Expr { alias: Some(a), .. } if a == "count"
                    ));
                } else {
                    panic!("expected Query");
                }
            }
            other => panic!("expected Select, got {other:?}"),
        }

        // 3. Scalar CREATE FUNCTION without AS and with WITH options
        let f1 = parse_batch(
            "CREATE FUNCTION [dbo].[f_no_as]() RETURNS INT BEGIN RETURN 42; END",
        )
        .unwrap();
        assert!(matches!(f1.statements[0], Stmt::CreateFunction(_)));

        let f2 = parse_batch(
            "CREATE FUNCTION [dbo].[f_with_opts](@x INT) RETURNS INT WITH SCHEMABINDING, RETURNS NULL ON NULL INPUT AS BEGIN RETURN @x + 1; END",
        )
        .unwrap();
        assert!(matches!(f2.statements[0], Stmt::CreateFunction(_)));

        // 4. Unicode / Turkish identifiers & NBSP whitespace
        let u1 = parse_batch(
            "DECLARE\u{00A0}@ofisİd INT = 7, @şube NVARCHAR(20) = N'İzmir';
             SELECT @ofisİd AS ödemeTutarı;",
        )
        .unwrap();
        assert_eq!(u1.statements.len(), 2);
    }

    #[test]
    fn v052_wildcard_with_exec_as_cursor_open_go_alias_update_var_xml_schema_and_constraints() {
        // 1. Qualified wildcard `o.*` before FROM and before comma
        let w1 = parse_batch("CREATE PROCEDURE dbo.spW @id INT AS SELECT o.* FROM Ofis o WHERE Id = @id;").unwrap();
        assert!(matches!(w1.statements[0], Stmt::CreateProcedure(_)));
        let w2 = parse_batch("SELECT o.*, a.Id FROM Ofis o JOIN Acente a ON a.Id = o.Id;").unwrap();
        assert!(matches!(w2.statements[0], Stmt::Select(_)));

        // 2. WITH EXECUTE AS on PROCEDURE & FUNCTION
        let ex1 = parse_batch(
            "CREATE PROCEDURE dbo.spExecAs @x INT WITH EXECUTE AS 'dbo' AS BEGIN SELECT @x; END",
        )
        .unwrap();
        assert!(matches!(ex1.statements[0], Stmt::CreateProcedure(_)));
        let ex2 = parse_batch(
            "CREATE FUNCTION dbo.fnExecAs() RETURNS INT WITH EXECUTE AS N'dbo' AS BEGIN RETURN 1; END",
        )
        .unwrap();
        assert!(matches!(ex2.statements[0], Stmt::CreateFunction(_)));

        // 3. DECLARE ... CURSOR FOR SELECT ... FROM tbl OPEN ... (OPEN not eaten as table alias)
        let cur = parse_batch(
            "CREATE PROCEDURE dbo.spCur AS BEGIN DECLARE ofis_cursor CURSOR FOR SELECT Id FROM Ofis OPEN ofis_cursor CLOSE ofis_cursor DEALLOCATE ofis_cursor END",
        )
        .unwrap();
        assert!(matches!(cur.statements[0], Stmt::CreateProcedure(_)));

        // 4. `go` as non-standalone table alias (while standalone GO still splits batches)
        let go_b = parse_batches("SELECT go.Id FROM #Tmp t LEFT JOIN #Grup go ON go.Id = t.Id;\nGO\nSELECT 1;").unwrap();
        assert_eq!(go_b.len(), 2);

        // 5. Typed XML(schema_collection) & comma-less table CONSTRAINT
        let xml_b = parse_batch(
            "DECLARE @x XML(dbo.LINK_XML_SCHEMA);
             CREATE TABLE dbo.sysdiagrams (id INT IDENTITY PRIMARY KEY, name SYSNAME NOT NULL, def VARBINARY(MAX) CONSTRAINT UK_name UNIQUE (id, name));",
        )
        .unwrap();
        assert_eq!(xml_b.statements.len(), 2);

        // 6. UPDATE ... SET col = expr, @var = expr & BEGIN TRANSACTION proc body
        let upd_p = parse_batch(
            "CREATE PROCEDURE dbo.spBanko AS BEGIN TRANSACTION DECLARE @f BIT = 0 UPDATE Vize SET Statu = 3, @f = 1 WHERE Id = 1 SELECT @f COMMIT TRANSACTION",
        )
        .unwrap();
        match &upd_p.statements[0] {
            Stmt::CreateProcedure(p) => assert!(p.body.len() >= 4),
            other => panic!("expected CreateProcedure, got {other:?}"),
        }
    }

    #[test]
    fn v053_execute_as_caller_self_owner_and_login() {
        for sql in [
            "EXECUTE AS CALLER;",
            "EXECUTE AS SELF;",
            "EXECUTE AS OWNER;",
            "EXECUTE AS LOGIN = 'sa';",
            "CREATE PROCEDURE dbo.sp_diag AS BEGIN EXECUTE AS CALLER; SELECT 1; END",
        ] {
            let b = parse_batch(sql).expect(sql);
            assert!(!b.statements.is_empty());
        }
    }
}
