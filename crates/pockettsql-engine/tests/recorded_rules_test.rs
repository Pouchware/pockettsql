//! Rules that recorded answers of SQL Server 2022 showed.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

/// The rows and errors of a batch.
fn run(s: &mut Session, sql: &str) -> String {
    let out = match s.execute_batch(sql) {
        Ok(out) => out,
        Err(e) => return format!("E{}.{}", e.number, e.state),
    };
    out.into_iter().flat_map(|o| match o {
        ExecOutput::ResultSet(r) => r.rows.iter().map(|row| {
            row.iter().map(|v| if v.is_null() { "NULL".into() } else { v.to_display_string() }).collect::<Vec<_>>().join(" ")
        }).collect(),
        ExecOutput::Error(e) => vec![format!("E{}.{}", e.number, e.state)],
        _ => Vec::new(),
    }).collect::<Vec<_>>().join(";")
}

#[test]
fn a_view_in_parentheses_needs_column_names() {
    let mut s = session();
    assert_eq!(run(&mut s, "CREATE VIEW v1 AS (SELECT DATEADD(month, 1, '2021-01-01'))"), "E4511.1");
    assert_eq!(run(&mut s, "CREATE VIEW v2 AS ((SELECT 1 AS a))"), "");
    assert_eq!(run(&mut s, "SELECT a FROM v2"), "1");
}

#[test]
fn a_conversion_takes_only_system_types() {
    let mut s = session();
    run(&mut s, "CREATE TYPE ty FROM int");
    assert_eq!(run(&mut s, "SELECT CAST(1 AS ty)"), "E243.2");
    assert_eq!(run(&mut s, "SELECT CAST(1 AS float8)"), "E243.1");
}

#[test]
fn savepoints_with_the_same_name_end_one_by_one() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int)");
    for written in [false, true] {
        run(&mut s, "BEGIN TRAN; INSERT t VALUES (1); SAVE TRAN sp1; INSERT t VALUES (2); SAVE TRAN sp2; INSERT t VALUES (3); SAVE TRAN SP2; INSERT t VALUES (4)");
        if written {
            assert_eq!(run(&mut s, "SELECT COUNT(*) FROM t"), "4");
        }
        assert_eq!(run(&mut s, "ROLLBACK TRAN sp2; SELECT COUNT(*) FROM t"), "3");
        assert_eq!(run(&mut s, "ROLLBACK TRAN sp2; SELECT COUNT(*) FROM t"), "2");
        assert_eq!(run(&mut s, "ROLLBACK TRAN sp1; SELECT COUNT(*) FROM t; ROLLBACK"), "1");
    }
}

#[test]
fn a_trigger_can_roll_back_to_a_savepoint_of_an_outer_trigger() {
    let mut s = session();
    for sql in [
        "CREATE TABLE t1 (a int); CREATE TABLE t2 (a int); CREATE TABLE t3 (a int); INSERT t2 VALUES (1); INSERT t3 VALUES (1)",
        "CREATE TRIGGER r1 ON t1 INSTEAD OF INSERT AS BEGIN TRAN; UPDATE t2 SET a = 2; COMMIT; SELECT a FROM inserted",
        "CREATE TRIGGER r2 ON t2 INSTEAD OF UPDATE AS SAVE TRAN sp1; SAVE TRAN sp2; DELETE t3; ROLLBACK TRAN sp1",
        "CREATE TRIGGER r3 ON t3 INSTEAD OF DELETE AS INSERT t3 VALUES (1); ROLLBACK TRAN sp2",
    ] {
        assert_eq!(run(&mut s, sql), "", "{sql}");
    }
    assert_eq!(run(&mut s, "INSERT t1 VALUES (2)"), "2");
    assert_eq!(run(&mut s, "BEGIN TRAN; INSERT t1 VALUES (3); SELECT @@TRANCOUNT; COMMIT; SELECT COUNT(*) FROM t3"), "3;1;1");
}

#[test]
fn a_constraint_of_the_table_can_follow_a_column_without_a_comma() {
    let mut s = session();
    assert_eq!(run(&mut s, "CREATE TABLE t (a int UNIQUE (a DESC), b varchar(30) UNIQUE (b ASC), c int NOT NULL PRIMARY KEY (c))"), "");
    assert_eq!(run(&mut s, "SELECT COUNT(*) FROM sys.indexes WHERE object_id = OBJECT_ID('t')"), "3");
}

#[test]
fn date_parts_become_integers() {
    let mut s = session();
    assert_eq!(run(&mut s, "DECLARE @a decimal(5, 2) = 12.34; SELECT DATEFROMPARTS(2024, @a, 1)"), "2024-12-01");
    assert_eq!(run(&mut s, "DECLARE @a decimal(5, 2) = -999.99; SELECT DATEFROMPARTS(2024, @a, 1)"), "E289.1");
    assert_eq!(run(&mut s, "DECLARE @a char(5) = 'ab'; SELECT DATEFROMPARTS(2024, @a, 1)"), "E245.1");
    assert_eq!(run(&mut s, "DECLARE @a char(5) = 'ab'; SELECT OBJECT_NAME(@a)"), "E245.1");
    assert_eq!(run(&mut s, "DECLARE @a date = '2024-02-29'; SELECT OBJECT_NAME(@a)"), "E206.2");
}

#[test]
fn a_function_can_return_an_alias_type() {
    let mut s = session();
    run(&mut s, "CREATE TYPE phone FROM nvarchar(20) NOT NULL");
    run(&mut s, "CREATE FUNCTION f (@p phone) RETURNS phone AS BEGIN RETURN @p END");
    assert_eq!(run(&mut s, "DECLARE @p phone = N'123'; SELECT dbo.f(@p)"), "123");
    run(&mut s, "CREATE FUNCTION g (@p phone) RETURNS TABLE AS RETURN (SELECT @p AS a)");
    assert_eq!(run(&mut s, "SELECT a FROM g(N'45')"), "45");
    run(&mut s, "CREATE FUNCTION h (@p phone) RETURNS phone AS BEGIN DECLARE @q phone = @p; SET @q = @q + N'0'; RETURN @q END");
    assert_eq!(run(&mut s, "SELECT dbo.h(N'6')"), "60");
}

#[test]
fn every_reader_of_date_text_follows_the_same_rules() {
    let mut s = session();
    run(&mut s, "CREATE TABLE d (a datetime2(3), b time(3))");
    run(&mut s, "INSERT d VALUES ('Apr24 14:30', '11: 22 :12')");
    assert_eq!(run(&mut s, "SELECT CONVERT(varchar(30), a, 121) + '|' + CONVERT(varchar(30), b, 121) FROM d"),
        "2024-04-01 14:30:00.000|11:22:12.000");
    assert_eq!(run(&mut s, "DECLARE @d datetime2(0) = 'Apr24 14:30'; SELECT CONVERT(varchar(30), @d, 120)"), "2024-04-01 14:30:00");
    assert_eq!(run(&mut s, "DECLARE @d date = '12, Apr, 2024'; SELECT @d"), "E241.1");
}

#[test]
fn a_stored_column_refuses_conversions_that_depend_on_the_session() {
    let mut s = session();
    for (value, stored) in [
        ("CAST(CAST('01-01-2012' AS sql_variant) AS varchar(10))", false), ("CAST(CAST('01:01' AS datetime) AS nchar(10))", false),
        ("CAST(CAST('01-01-2012' AS varchar(10)) AS datetime2)", false), ("CAST(CAST('01-01-2012' AS date) AS datetime)", false),
        ("CONVERT(varchar(30), a, 101)", true), ("CONVERT(varchar(30), a, 107)", false), ("CONVERT(varchar(30), a)", false),
    ] {
        let found = run(&mut s, &format!("CREATE TABLE c (a DATETIME, b AS {value} PERSISTED); DROP TABLE c"));
        assert_eq!(found.starts_with("E4936"), !stored, "{value}: {found}");
    }
}

#[test]
fn a_function_has_no_transaction() {
    let mut s = session();
    assert_eq!(run(&mut s, "CREATE FUNCTION f() RETURNS int AS BEGIN BEGIN TRANSACTION RETURN 1 END"), "E443.15");
    assert_eq!(run(&mut s, "CREATE VIEW v AS SELECT nothing_known(1) AS a"), "E195.10");
}

#[test]
fn the_date_order_of_the_session_can_have_the_year_inside() {
    let mut s = session();
    assert_eq!(run(&mut s, "SET DATEFORMAT myd; SELECT DATENAME(month, '06-2025-03')"), "June");
    assert_eq!(run(&mut s, "SET DATEFORMAT dym; SELECT DATENAME(month, '06-2025-03')"), "March");
    assert_eq!(run(&mut s, "SET DATEFORMAT mdy; SELECT CAST('06-2025-03' AS date)"), "E241.1");
}

#[test]
fn a_type_with_a_wrong_size_has_the_error_of_its_place() {
    let mut s = session();
    for (sql, error) in [
        ("CREATE TABLE sz (a VARCHAR(8001))", "E131.2"),
        ("CREATE TABLE sz (a NCHAR(4001))", "E2717.2"),
        ("CREATE TABLE sz (a DECIMAL(39, 37))", "E2750.1"),
        ("CREATE TABLE sz (a INT, varchar(5))", "E173.13"),
        ("CREATE TABLE sz ()", "E102.1"),
        ("CREATE TABLE sz (a INT, REFERENCES t(a))", "E142.2"),
        ("DECLARE @a NVARCHAR(4001)", "E2717.2"),
        ("DECLARE @a CHAR(8001)", "E131.3"),
        ("DECLARE @a SMALLDATETIME(2)", "E2716.1"),
        ("SELECT CAST(1 AS NVARCHAR(4001))", "E131.1"),
        ("SELECT CAST(1 AS NUMERIC(39, 38))", "E2717.1"),
        ("SELECT CAST(1 AS NUMERIC(38, 39))", "E192.1"),
        ("SELECT CAST(1 AS NUMERIC(0, 1))", "E1001.1"),
        ("SELECT CAST('10:00' AS TIME(10))", "E1002.1"),
        ("SELECT CONVERT(SMALLDATETIME(1), '01/01/98')", "E291.1"),
        ("CREATE TYPE ty FROM VARCHAR", "E2724.1"),
        ("SELECT 99999999999999999999999999999999999999.99", "E1007.1"),
        ("SELECT 1.79E+309", "E168.1"),
    ] {
        assert_eq!(run(&mut s, sql), error, "{sql}");
    }
    assert_eq!(run(&mut s, "DECLARE @a VARBINARY = 0x1234; SELECT DATALENGTH(@a)"), "1");
}

#[test]
fn a_module_is_refused_when_it_is_created() {
    let mut s = session();
    run(&mut s, "CREATE TABLE md (a INT)");
    run(&mut s, "CREATE TRIGGER md_1 ON md INSTEAD OF INSERT AS SELECT 1");
    for (sql, error) in [
        ("CREATE PROCEDURE p @a no_such_type AS SELECT 1", "E2715.3"),
        ("CREATE PROCEDURE p AS DECLARE @a no_such_type", "E2715.3"),
        ("CREATE PROCEDURE p AS SELECT CAST(1 AS fixeddecimal)", "E243.1"),
        ("CREATE PROCEDURE p AS SELECT geometry::Nothing()", "E6506.10"),
        ("CREATE PROCEDURE p @a CURSOR OUTPUT VARYING AS SELECT 1", "E1051.2"),
        ("CREATE FUNCTION f() RETURNS TEXT AS BEGIN RETURN 'a' END", "E2733.1"),
        ("CREATE FUNCTION f(@a INT) RETURNS INT AS BEGIN IF @a = 1 RETURN 1 ELSE RETURN 2 END", "E455.2"),
        ("CREATE FUNCTION f() RETURNS INT AS BEGIN DROP TABLE md RETURN 1 END", "E443.14"),
        ("CREATE FUNCTION f() RETURNS INT AS BEGIN DECLARE @t TABLE (a INT) INSERT @t OUTPUT inserted.a VALUES (1) RETURN 1 END", "E443.15"),
        ("CREATE TRIGGER md_2 ON md INSTEAD OF INSERT AS SELECT 1", "E2111.1"),
        ("DECLARE c SCROLL CURSOR FAST_FORWARD FOR SELECT a FROM md", "E1049.1"),
        ("DECLARE @a INT; SELECT @a = a, a FROM md", "E141.1"),
        ("SELECT (geometry)::STGeomFromText('POINT (1 2)', 0)", "E102.1"),
        ("SELECT xml::Nothing()", "E258.1"),
        ("SELECT geometry::Nothing", "E6592.3"),
    ] {
        assert_eq!(run(&mut s, sql), error, "{sql}");
    }
}

#[test]
fn a_comparison_can_have_a_blank_inside() {
    let mut s = session();
    assert_eq!(run(&mut s, "SELECT CASE WHEN 0! =1 AND 1< >2 AND 2> =2 AND 1<  =1 AND 1! >1 AND 1! <1 THEN 'yes' ELSE 'no' END"), "yes");
    assert_eq!(run(&mut s, "SELECT [sys].[geometry]::STGeomFromText('POINT (1 2)', 0).STAsText()"), "POINT (1 2)");
}

#[test]
fn insert_execute_is_one_unit() {
    let mut s = session();
    run(&mut s, "CREATE TABLE ie1 (a INT); CREATE TABLE ie2 (a INT)");
    let count = "SELECT (SELECT COUNT(*) FROM ie1) * 10 + (SELECT COUNT(*) FROM ie2)";
    run(&mut s, "CREATE PROCEDURE ie_commit AS INSERT INTO ie1 VALUES (3); COMMIT; SELECT * FROM ie1");
    run(&mut s, "CREATE PROCEDURE ie_twice AS BEGIN TRAN INSERT INTO ie1 VALUES (3); COMMIT; COMMIT; SELECT * FROM ie1");
    run(&mut s, "CREATE PROCEDURE ie_back AS INSERT INTO ie1 VALUES (3); ROLLBACK; SELECT * FROM ie1");
    run(&mut s, "CREATE PROCEDURE ie_good AS BEGIN TRAN INSERT INTO ie1 VALUES (3); COMMIT; SELECT * FROM ie1");
    for (procedure, error) in [("ie_commit", "E3916.0"), ("ie_twice", "E3916.0"), ("ie_back", "E3915.0")] {
        assert_eq!(run(&mut s, &format!("INSERT INTO ie2 EXECUTE {procedure}")), error, "{procedure}");
        assert_eq!(run(&mut s, count), "0", "{procedure}");
        assert_eq!(run(&mut s, "SELECT @@TRANCOUNT"), "0", "{procedure}");
    }
    run(&mut s, "INSERT INTO ie2 EXECUTE ie_good");
    assert_eq!(run(&mut s, count), "11");
    assert_eq!(run(&mut s, "SELECT @@TRANCOUNT"), "0");
}

#[test]
fn a_table_that_exists_ends_the_batch_of_the_caller() {
    let mut s = session();
    run(&mut s, "CREATE TABLE ex (a INT)");
    run(&mut s, "CREATE PROCEDURE ex_1 AS CREATE TABLE ex (a INT)");
    assert_eq!(run(&mut s, "EXEC ex_1; INSERT INTO ex VALUES (1)"), "E2714.6");
    assert_eq!(run(&mut s, "SELECT COUNT(*) FROM ex"), "0");
}

#[test]
fn a_cursor_on_a_table_variable_ends_with_its_batch() {
    let mut s = session();
    let batch = "DECLARE @t TABLE (a INT); INSERT @t VALUES (1); DECLARE @a INT; DECLARE c CURSOR FOR SELECT a FROM @t; \
        OPEN c; FETCH NEXT FROM c INTO @a; SELECT @a";
    assert_eq!(run(&mut s, batch), "1");
    assert_eq!(run(&mut s, batch), "1");
}

#[test]
fn values_have_the_recorded_text() {
    let mut s = session();
    run(&mut s, "CREATE SCHEMA tq");
    run(&mut s, "CREATE TABLE tq.t (a INT); INSERT INTO tq.t VALUES (1)");
    run(&mut s, "UPDATE tq.t SET tq.t.a = 2 FROM tq.t AS x");
    for (sql, value) in [
        ("SELECT a FROM tq.t", "2"),
        ("SELECT ISNUMERIC(CHAR(9) + CHAR(10))", "1"),
        ("SELECT ISNUMERIC(' ' + CHAR(13))", "1"),
        ("SELECT ISNUMERIC('  ')", "0"),
        ("SELECT CONVERT(VARCHAR, CAST(1234.1357 AS MONEY))", "1234.14"),
        ("SELECT CONVERT(VARCHAR, CAST(1234.1357 AS MONEY), 0)", "1234.14"),
        ("SELECT CONVERT(VARCHAR, CAST(1234.1357 AS MONEY), 2)", "1234.1357"),
        ("SELECT CONVERT(VARCHAR, CAST(1234.1357 AS MONEY), 16)", "1,234.14"),
        ("SELECT CONVERT(VARCHAR, CAST(1234.1357 AS MONEY), -1)", "1,234.14"),
        ("SELECT CASE 2 WHEN 1 THEN CAST(N'\u{e7}' AS VARCHAR(100)) WHEN 2 THEN CAST(N'\u{767b}' AS NTEXT) END", "\u{767b}"),
        ("SELECT CASE 1 WHEN 1 THEN CAST(N'\u{767b}' AS NVARCHAR(100)) WHEN 2 THEN CAST(N'x' AS TEXT) END", "?"),
        ("SELECT DATALENGTH(CAST(N'\u{1f642}' AS NCHAR(5)))", "10"),
        ("SELECT DATALENGTH(CAST(N'\u{1f642}\u{1f642}\u{1f642}' AS NVARCHAR(4)))", "8"),
    ] {
        assert_eq!(run(&mut s, sql), value, "{sql}");
    }
    let Err(error) = s.execute_batch("SELECT CAST(1 AS float8), CAST(2 AS float8)") else { panic!("the type is unknown") };
    assert_eq!((error.number, error.trailing_info.map(|next| next.number)), (243, Some(243)));
}

/// Type, style, text and result of conversions that ran on SQL Server 2022.
#[test]
fn text_converts_to_dates_as_recorded() {
    let mut s = session();
    let mut wrong = Vec::new();
    for line in include_str!("recorded_dates.tsv").lines() {
        let [ty, style, text, expected] = line.split('\t').collect::<Vec<_>>()[..] else { panic!("{line}") };
        let style = if style.is_empty() { String::new() } else { format!(", {style}") };
        let value = format!("CONVERT({ty}, N'{}'{style})", text.replace('\'', "''"));
        let found = if expected.starts_with('E') {
            let found = run(&mut s, &format!("SELECT {value}"));
            found.split('.').next().unwrap_or_default().to_owned()
        } else {
            let end = match ty { "date" => 10, "datetime" => 23, _ => expected.len() };
            let expected_date = &expected[..end];
            run(&mut s, &format!("SELECT IIF({value} = CAST('{expected_date}' AS {}), '{expected}', CONVERT(varchar(40), {value}, 121))",
                if ty == "smalldatetime" { "datetime2" } else { ty }))
        };
        if found != expected {
            wrong.push(format!("{ty} '{text}' {style}: {expected}, not {found}"));
        }
    }
    assert!(wrong.is_empty(), "{} differ:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn auto_mode_looks_through_a_table_expression_with_an_alias() {
    let mut s = session();
    run(&mut s, "CREATE TABLE c (id int, name varchar(9)); INSERT c VALUES (1, 'x')");
    let with = "WITH e AS (SELECT id, name FROM c)";
    for (query, expected) in [
        ("SELECT a.id, a.name FROM e a FOR XML AUTO", r#"<c id="1" name="x"/>"#),
        ("SELECT e.id, e.name FROM e FOR XML AUTO", r#"<e id="1" name="x"/>"#),
        ("SELECT * FROM (SELECT a.id FROM e a FOR XML AUTO) q(r) FOR XML AUTO", r#"<q r="&lt;c id=&quot;1&quot;/&gt;"/>"#),
        // Two readers of one table have different elements.
        ("SELECT a.id, b.name FROM e a JOIN e b ON a.id = b.id FOR JSON AUTO", r#"[{"id":1,"c":[{"name":"x"}]}]"#),
    ] {
        assert_eq!(run(&mut s, &format!("{with} {query}")), expected, "{query}");
    }
}

#[test]
fn valid_statements_that_were_refused() {
    let mut s = session();
    for sql in [
        "CREATE FUNCTION f (@a int, @b int) RETURNS TABLE AS RETURN SELECT v FROM (VALUES (@a), (@b)) q(v)",
        "CREATE FUNCTION inner_f (@a int) RETURNS int AS BEGIN RETURN @a * 2 END",
        "CREATE FUNCTION outer_f (@a int) RETURNS int AS BEGIN DECLARE @r int; EXEC @r = inner_f @a; RETURN @r END",
        "CREATE PROC cut @c varbinary, @f binary AS SELECT DATALENGTH(@c), DATALENGTH(@f)",
        "CREATE TABLE #o (n int IDENTITY, a int); CREATE TABLE t (a int); INSERT t VALUES (1); SET IDENTITY_INSERT #o ON; UPDATE t SET a = 2 OUTPUT inserted.a INTO #o",
    ] {
        assert_eq!(run(&mut s, sql), "", "{sql}");
    }
    for (sql, expected) in [
        ("SELECT v FROM f(3, 4) ORDER BY v", "3;4"),
        ("SELECT dbo.outer_f(5)", "10"),
        ("DECLARE @c varbinary(2) = 0xABCD, @f binary(2) = 0x1234; EXEC cut @c, @f", "1 1"),
        ("SELECT n, a FROM #o", "1 2"),
        ("SELECT TOP 2147483648 a FROM t", "2"),
        ("SELECT CAST(CAST('9999-12-31 23:59:59.9999999' AS datetime2) AS datetime)", "9999-12-31 23:59:59.997"),
        ("SELECT CONVERT(varchar(30), CAST(CAST(0x AS binary) AS datetime2(0)), 121)", "0001-01-01 00:00:00"),
        ("SELECT CAST('\\ .6431,,7431,85,12,97 ' AS money)", "0.6432"),
        ("DECLARE @h int, @v int; EXEC sp_prepexec @h OUT, N'@a int, @o int OUTPUT', N'SET @o = @a', 30, @v OUTPUT; SELECT @v; EXEC sp_unprepare @h", "30"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_table_parameter_is_read_only() {
    let mut s = session();
    run(&mut s, "CREATE TYPE tt AS TABLE (a int)");
    run(&mut s, "CREATE TYPE al FROM int");
    assert_eq!(run(&mut s, "CREATE FUNCTION f (@t tt) RETURNS int AS BEGIN RETURN 1 END"), "E352.1");
    assert_eq!(run(&mut s, "CREATE FUNCTION f (@a int, @b int READONLY) RETURNS int AS BEGIN RETURN 1 END"), "E346.1");
    assert_eq!(run(&mut s, "CREATE FUNCTION f (@t tt READONLY, @a al) RETURNS int AS BEGIN RETURN 1 END"), "");
}

#[test]
fn a_trigger_is_in_the_schema_of_its_table() {
    let mut s = session();
    run(&mut s, "CREATE SCHEMA x");
    run(&mut s, "CREATE TABLE x.t (a int)");
    assert_eq!(run(&mut s, "CREATE TRIGGER dbo.r ON x.t AFTER INSERT AS SELECT 1"), "E2103.1");
    assert_eq!(run(&mut s, "CREATE TRIGGER r ON x.t AFTER INSERT AS SELECT 1"), "");
    assert_eq!(run(&mut s, "SELECT IIF(OBJECT_ID('x.r') IS NULL, 0, 1)"), "1");
}

#[test]
fn an_unknown_column_of_a_default_ends_only_the_procedure() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int)");
    run(&mut s, "CREATE PROC p AS ALTER TABLE t ADD CONSTRAINT d DEFAULT 1 FOR b; SELECT 'inside'");
    assert_eq!(run(&mut s, "ALTER TABLE t ADD CONSTRAINT d DEFAULT 1 FOR b; SELECT 'after'"), "E1752.0");
    assert!(run(&mut s, "EXEC p; SELECT 'after'").ends_with("after"));
    assert_eq!(run(&mut s, "BEGIN TRY BEGIN TRAN; EXEC p END TRY BEGIN CATCH SELECT XACT_STATE() END CATCH; ROLLBACK"), "1");
}

#[test]
fn a_variable_holds_its_declared_length_on_every_path() {
    let mut s = session();
    run(&mut s, "CREATE PROC p @a nchar(5), @b nchar, @c char(5), @d char, @e binary(3) AS SELECT @a + '|', @b + '|', @c + '|', @d + '|', @e");
    for (sql, expected) in [
        ("DECLARE @a char(10); SELECT @a = '12345678901234567890'; SELECT LEN(@a), DATALENGTH(@a)", "10 10"),
        ("DECLARE @a nchar(10); SELECT @a = '12345678901234567890'; SELECT LEN(@a), DATALENGTH(@a)", "10 20"),
        ("DECLARE @a char(4); SELECT @a = 'ab'; SELECT @a + '|'", "ab  |"),
        ("DECLARE @a varchar(3); SELECT @a = 'àáâãä'; SELECT @a", "àáâ"),
        ("EXEC p N'ab', N'cd', 'ef', 'gh', 0x01", "ab   | c| ef   | g| 0x010000"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn set_in_an_update_names_only_the_target() {
    let mut s = session();
    run(&mut s, "CREATE SCHEMA x");
    run(&mut s, "CREATE TABLE x.t (a int); CREATE TABLE u (a int); CREATE TABLE v (a int); INSERT x.t VALUES (1); INSERT u VALUES (1)");
    for (sql, expected) in [
        ("UPDATE k SET t.a = 2 FROM x.t AS k", "E4104.1"),
        ("UPDATE k SET x.t.a = 2 FROM x.t AS k", "E4104.1"),
        ("UPDATE x.t SET k.a = 2 FROM x.t AS k", "E4104.1"),
        ("UPDATE x.t SET x.t.a = 2 FROM x.t AS k; SELECT a FROM x.t", "2"),
        ("UPDATE t SET x.t.a = 3 FROM x.t; SELECT a FROM x.t", "3"),
        ("UPDATE u SET dbo.u.a = 4 FROM u AS k; SELECT a FROM u", "4"),
        ("UPDATE x.t SET a = 0 FROM v AS t", "E1012.1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn values_out_of_the_accepted_types_get_the_recorded_errors() {
    let mut s = session();
    for (sql, expected) in [
        ("SET DATEFIRST 8", "E2742.1"),
        ("SET DATEFIRST 3.5", "E2743.3"),
        ("SET DATEFIRST NULL", "E2743.3"),
        ("SELECT SUBSTRING(NULL, 1, 1)", "E8116.1"),
        ("SELECT COUNT(NULL)", "E8117.1"),
        ("SELECT CAST('nan' AS float)", "E8114.5"),
        ("SELECT sys.getdate()", "E4121.1"),
        ("EXEC sp_describe_undeclared_parameters 'SELECT @a'", "E214.21"),
        ("DECLARE @h int; EXEC sp_prepare @h OUT, NULL, 'SELECT 1'; EXEC sp_execute @h; EXEC sp_unprepare @h; SELECT 1", "E214.2;E8179.4;E8179.8;1"),
        ("DECLARE @s nvarchar(9); EXEC sp_describe_undeclared_parameters @s", "E214.21"),
        ("SELECT CAST(1 AS money) + CAST(9223372036854775807 AS bigint)", "E8115.2"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn an_unknown_object_in_ddl_ends_the_transaction() {
    let mut s = session();
    run(&mut s, "CREATE PROC p1 AS TRUNCATE TABLE nothing");
    run(&mut s, "CREATE PROC p2 AS CREATE UNIQUE INDEX i ON nothing (a)");
    run(&mut s, "CREATE PROC p3 AS CREATE TABLE k (a int, FOREIGN KEY (a) REFERENCES nothing (a))");
    for name in ["p1", "p2", "p3"] {
        run(&mut s, "BEGIN TRAN");
        run(&mut s, &format!("EXEC {name}"));
        assert_eq!(run(&mut s, "SELECT @@TRANCOUNT; IF @@TRANCOUNT > 0 ROLLBACK"), "0", "{name}");
    }
}

#[test]
fn columns_follow_the_recorded_rules_of_their_declaration() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int, b AS a + 1); CREATE TABLE u (a int)");
    for (sql, expected) in [
        ("CREATE TABLE v (a int, b AS a, c AS b)", "E1759.0"),
        ("ALTER TABLE t ADD c AS b * 2", "E1759.0"),
        ("ALTER TABLE t ALTER COLUMN a int COLLATE Latin1_General_CI_AS NOT NULL", "E447.1"),
        ("ALTER TABLE u ADD s sysname", ""),
        ("INSERT u VALUES (1, NULL); SELECT s FROM u", "NULL"),
        ("SELECT * FROM (VALUES (1, 2)) AS q", "E8155.2"),
        ("SELECT a, GROUPING_ID() FROM (VALUES (5)) AS q (a) GROUP BY ROLLUP(a)", "5 0;NULL 0"),
        ("SELECT CAST(CAST(CAST('abc' AS varbinary(3)) AS sql_variant) AS varchar(3))", "abc"),
        ("DECLARE @c char(10) = '1234ABCD'; SELECT CONVERT(binary(5), @c, 2)", "0x1234ABCD00"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn repeated_statements_follow_the_language_of_the_session() {
    let mut s = session();
    run(&mut s, "CREATE TABLE d (r nvarchar(20))");
    let (read, write) = ("SELECT DATENAME(weekday, '2025-06-30')", "INSERT d VALUES (DATENAME(weekday, '2025-06-30'))");
    for (language, day) in [("us_english", "Monday"), ("French", "lundi"), ("us_english", "Monday")] {
        run(&mut s, &format!("SET LANGUAGE {language}"));
        for _ in 0..3 {
            assert_eq!(run(&mut s, read), day);
            run(&mut s, write);
        }
        assert_eq!(run(&mut s, "SELECT DISTINCT r FROM d; DELETE d"), day);
    }
}

#[test]
fn insert_exec_follows_the_recorded_rules() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int); CREATE TABLE u (a int)");
    run(&mut s, "CREATE PROC inside AS SELECT 1");
    run(&mut s, "CREATE PROC outside AS INSERT t EXEC inside; SELECT 2");
    run(&mut s, "CREATE PROC alters AS ALTER TABLE u ADD b int");
    run(&mut s, "CREATE PROC xml_rows AS SELECT 1 AS a FOR XML RAW");
    run(&mut s, "INSERT u EXEC outside");
    assert_eq!(run(&mut s, "SELECT COUNT(*) FROM t"), "0");
    assert_eq!(run(&mut s, "SELECT a FROM u"), "2");
    for _ in 0..2 {
        assert_eq!(run(&mut s, "INSERT u EXEC alters"), "E556.3");
    }
    assert_eq!(run(&mut s, "CREATE TABLE x (v ntext); INSERT x EXEC xml_rows"), "E6819.5");
    assert_eq!(run(&mut s, "EXEC inside 1"), "E8146.2");
}

#[test]
fn the_parser_refuses_what_the_record_shows() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int, d date); INSERT t VALUES (1, '2024-01-15')");
    for (sql, expected) in [
        ("GOTO x BEGIN TRY x: SELECT 1 END TRY BEGIN CATCH END CATCH", "E1026.0"),
        ("BEGIN TRY x: SELECT 1 END TRY BEGIN CATCH GOTO x END CATCH", "E1026.0"),
        ("BEGIN TRY GOTO x END TRY BEGIN CATCH END CATCH x: SELECT 1", "1"),
        ("CREATE TABLE [] (a int)", "E1038.4"),
        ("SELECT a AS '' FROM t", "E1038.4"),
        ("DECLARE @n int, @c int; DECLARE k CURSOR FOR SELECT a FROM t; FETCH NEXT FROM @n INTO @c", "E16948.4"),
        ("SELECT a FROM t ORDER BY a OFFSET 1.5 ROWS FETCH NEXT 1.5 ROWS ONLY", "E1060.1"),
        ("SELECT a FROM t ORDER BY a OFFSET 1.5 ROWS FETCH NEXT 1 ROWS ONLY", "E10743.1"),
        ("SELECT CONVERT(varchar(30), d, 14) FROM t", "E281.1"),
        ("SELECT CONVERT(varchar(30), d, 8) FROM t", "E8114.5"),
        ("SELECT CAST(CHAR(9) + '100' AS money)", "E235.0"),
        ("SELECT CAST(CHAR(9) AS money)", "0.0000"),
        ("SELECT CAST(1.5 AS decimal(5, 2)) COLLATE Latin1_General_CI_AS", "E447.0"),
        ("SELECT SWITCHOFFSET('2001-04-22 17:34:56.345', '+14:01')", "E9812.0"),
        ("CREATE TABLE w (a int) TEXTIMAGE_ON [PRIMARY]", "E1709.1"),
        ("CREATE TABLE w (a varchar(max)) TEXTIMAGE_ON [PRIMARY]", ""),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_rollback_ends_its_savepoint() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int)");
    for (sql, expected) in [
        ("BEGIN TRAN; SAVE TRAN s; ROLLBACK TRAN s; ROLLBACK TRAN s; SELECT @@TRANCOUNT; ROLLBACK", "E6401.1;1"),
        ("BEGIN TRAN; SAVE TRAN s; SAVE TRAN u; ROLLBACK TRAN s; ROLLBACK TRAN u; SELECT @@TRANCOUNT; ROLLBACK", "E6401.1;1"),
        ("BEGIN TRAN; SAVE TRAN a; INSERT t VALUES (1); SAVE TRAN b; INSERT t VALUES (2); ROLLBACK TRAN b; INSERT t VALUES (3); ROLLBACK TRAN b; SELECT SUM(a) FROM t; ROLLBACK TRAN a; SELECT COUNT(*) FROM t; ROLLBACK", "E6401.1;4;0"),
        ("BEGIN TRAN s; SAVE TRAN s; INSERT t VALUES (2); ROLLBACK TRAN s; SELECT @@TRANCOUNT; ROLLBACK TRAN s; SELECT @@TRANCOUNT", "1;0"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn goto_enters_a_block() {
    let mut s = session();
    run(&mut s, "CREATE FUNCTION gf() RETURNS int AS BEGIN DECLARE @i int = 0; GOTO x; WHILE @i < 3 BEGIN SET @i += 10; x: SET @i += 1 END; RETURN @i END");
    for (sql, expected) in [
        ("SELECT dbo.gf()", "12"),
        ("GOTO x; IF 1=1 SELECT 1 ELSE BEGIN x: SELECT 2 END; SELECT 3", "2;3"),
        ("GOTO x; BEGIN SELECT 1; BEGIN SELECT 2; x: SELECT 3 END; SELECT 4 END", "3;4"),
        ("IF 1=1 BEGIN GOTO y END ELSE BEGIN y: SELECT 9 END", "9"),
        ("DECLARE @i int = 0; GOTO x; WHILE @i < 3 BEGIN SELECT 100; x: SET @i += 1; SELECT @i END", "1;100;2;100;3"),
        ("RETURN 5", "E178.1"),
        ("CREATE TRIGGER trq ON q AFTER INSERT AS RETURN 1", "E178.1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn sp_prepare_describes_a_query() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int)");
    for (sql, expected) in [
        ("DECLARE @h int; EXEC sp_prepare @h OUT, N'', N'SELECT nocol FROM t'; SELECT @h", "E207.1;NULL"),
        ("DECLARE @h int; EXEC sp_prepare @h OUT, N'', N'SELECT * FROM nothere'; SELECT @h", "E208.1;NULL"),
        ("DECLARE @h int; EXEC sp_prepare @h OUT, N'', N'SELECT 1', 0; SELECT @h", "E214.3;NULL"),
        ("DECLARE @h int = 55; EXEC sp_prepexec @h OUT, N'', N'SELECT 1'; SELECT @h", "E8179.6;55"),
        ("EXEC sp_executesql N'', N'', @x = 1", ""),
        ("EXEC sp_executesql N'SELECT 1', N'', 5", "E8146.1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn clr_types_have_no_operators_and_few_conversions() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (g geometry, h hierarchyid, i int, v varchar(9))");
    for (sql, expected) in [
        ("SELECT 1 FROM t WHERE g = g", "E403.1"),
        ("SELECT 1 FROM t WHERE i = g", "E403.1"),
        ("SELECT 1 FROM t WHERE g = NULL", "E403.1"),
        ("SELECT g + 1 FROM t", "E403.1"),
        ("SELECT -h FROM t", "E403.1"),
        ("SELECT 1 FROM t WHERE h = i", "E206.2"),
        ("SELECT CAST(g AS int) FROM t", "E529.1"),
        ("SELECT TRY_CAST(i AS geometry) FROM t", "E529.1"),
        ("SELECT ISNULL(v, h) FROM t", "E257.3"),
        ("INSERT t (i) SELECT g FROM t", "E206.2"),
        ("SELECT DISTINCT g FROM t", "E421.1"),
        ("SELECT COUNT(*) FROM t WHERE h = '/1/' OR h = v", "0"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn an_alias_type_needs_a_plain_base() {
    let mut s = session();
    for (sql, expected) in [
        ("CREATE TYPE a FROM sysname", "E222.1"),
        ("CREATE TYPE a FROM hierarchyid", "E222.1"),
        ("CREATE TYPE a FROM rowversion", "E222.1"),
        ("CREATE TYPE a FROM nosuch", "E222.1"),
        ("CREATE TYPE a FROM xml", "E15226.1"),
        ("CREATE TYPE a FROM table", "E156.1"),
        ("CREATE TYPE x.y.a FROM int", "E117.2"),
        ("CREATE TYPE a FROM int", ""),
        ("CREATE TYPE b FROM a", "E222.1"),
        ("BEGIN TRAN; DROP TYPE nosuch", "E218.1"),
        ("SELECT @@TRANCOUNT", "0"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn table_options_are_the_last_part_of_a_table() {
    let mut s = session();
    for (sql, expected) in [
        ("CREATE TABLE t (a int) ON [PRIMARY] WITH (DATA_COMPRESSION = PAGE, XML_COMPRESSION = OFF)", ""),
        ("CREATE TABLE u (a int) WITH (DATA_COMPRESSION = PAGE) ON [PRIMARY]", "E156.1"),
        ("CREATE TABLE u (a int) WITH (PAD_INDEX = OFF)", "E102.1"),
        ("CREATE TABLE u (a int) WITH (DATA_COMPRESSION = COLUMNSTORE)", "E10798.1"),
        ("CREATE TABLE u (a int) WITH ()", "E102.1"),
        ("ALTER TABLE t SET (LOCK_ESCALATION = AUTO)", ""),
        ("ALTER TABLE t SET (LOCK_ESCALATION = x)", "E155.1"),
        ("ALTER TABLE t SET (nothing = 1)", "E102.1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn json_paths_and_documents_follow_the_record() {
    let mut s = session();
    for (sql, expected) in [
        ("SELECT JSON_VALUE('{\"a\":1}', 'lax$.a')", "1"),
        ("SELECT JSON_VALUE('{\"a\":1}', 'LAX $.a')", "E13607.3"),
        ("SELECT JSON_MODIFY('{\"a\":[1]}', 'append$.a', 2)", "{\"a\":[1,2]}"),
        ("SELECT JSON_MODIFY('{}', 'strict $.a', 1)", "E13608.2"),
        ("SELECT JSON_VALUE('5', '$')", "E13609.1"),
        ("SELECT COUNT(*) FROM OPENJSON('{}') WITH (a int)", "0"),
        ("SELECT COUNT(*) FROM OPENJSON('[{}]') WITH (a int)", "1"),
        ("SELECT * FROM OPENJSON('[1,2]') WITH (a int '$')", "1;2"),
        ("SELECT * FROM OPENJSON('{\"a\":1}', 'strict $.a')", "E13611.1"),
        ("SELECT * FROM OPENJSON('{\"a\":[]}', 'strict $.a') WITH (b int)", "E13611.2"),
        ("SELECT * FROM OPENJSON('{}', 'strict $.a')", "E13608.3"),
        ("SELECT * FROM OPENJSON('[{}]') WITH (a int 'strict $.a')", "E13608.6"),
        ("SELECT * FROM OPENJSON('5')", "E13609.4"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn texts_and_styles_that_a_conversion_refuses() {
    let mut s = session();
    for (sql, expected) in [
        ("SELECT CAST('2025-06-0314:30' AS datetime2)", "E241.1"),
        ("SELECT CAST('Jun 3 202514:30' AS datetime)", "E241.1"),
        ("SELECT CONVERT(varchar(30), CAST('2025-06-03+01:59' AS datetimeoffset), 121)", "2025-06-03 00:00:00.0000000 +0"),
        ("SELECT CONVERT(varchar(23), CAST('14:30 2025-06-03' AS datetime), 121)", "2025-06-03 14:30:00.000"),
        ("SELECT DATEDIFF_BIG(nanosecond, '1900-01-01', '3000-01-01')", "E535.0"),
        ("SELECT CONVERT(varbinary(4), 'ab', 3)", "E9809.1"),
        ("SELECT TRY_CONVERT(varbinary(4), 'ab', 3)", "NULL"),
        ("SELECT CONVERT(varchar(9), CONVERT(varbinary(max), 'ab', 3))", "ab"),
        ("SELECT STR(1.5, 5.0)", "E8116.1"),
        ("SELECT STR(1.5, CAST(5 AS bigint), CAST(1 AS tinyint))", "  1.5"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_type_clash_ends_the_batch_but_not_the_caller() {
    let mut s = session();
    for (sql, expected) in [
        ("CREATE TABLE #t (v date); INSERT #t SELECT CAST(1 AS bit); SELECT 'after'", "E206.2"),
        ("BEGIN TRAN; SELECT v + 1 FROM #t; SELECT 'after'", "E206.2"),
        ("SELECT @@TRANCOUNT", "0"),
        ("INSERT #t VALUES (1, 2); SELECT 'after'", "E213.1"),
        ("CREATE PROCEDURE p AS CREATE TABLE #p (v date); INSERT #p SELECT CAST(1 AS bit); SELECT 'in'", ""),
        ("EXEC p; SELECT 'after', @@ERROR", "E206.2;after 206"),
        ("CREATE PROCEDURE pd @d date AS SELECT 1", ""),
        ("EXEC pd 5; SELECT 'after'", "E206.2;after"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_caught_266_or_3701_dooms_the_transaction() {
    let mut s = session();
    run(&mut s, "CREATE PROCEDURE pt AS BEGIN TRAN");
    assert_eq!(run(&mut s, "BEGIN TRY EXEC pt END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH; ROLLBACK"), "266 -1");
    assert_eq!(run(&mut s, "SET XACT_ABORT ON; BEGIN TRAN; BEGIN TRY DROP TABLE nope END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH; ROLLBACK"),
        "3701 -1");
}

#[test]
fn functions_convert_ids_and_refuse_other_types() {
    let mut s = session();
    for (sql, expected) in [
        ("SELECT TYPE_NAME(1), TYPE_NAME(0), TYPE_NAME(56.9), DB_NAME(1.5), SCHEMA_NAME('1'), SUSER_NAME(0x01), SUSER_NAME(2)", "table void type int master dbo sa public"),
        ("DECLARE @a varchar(9) = 'x'; SELECT DB_NAME(@a)", "E245.1"),
        ("DECLARE @a date = '2020-01-01'; SELECT TYPE_NAME(@a)", "E206.2"),
        ("DECLARE @a datetime = '2020-01-01'; SELECT COL_NAME(1, @a)", "E257.3"),
        ("SELECT CHARINDEX(1, 'a1b')", "E8116.1"),
        ("DECLARE @a money = 1; SELECT SUBSTRING('abc', @a, 1)", "E8116.1"),
        ("SELECT ROUND(1.55, '1')", "E8116.1"),
        ("SELECT ROUND(1.55, 1.9)", "1.60"),
        ("SELECT PARSENAME('a.b', 2.5)", "a"),
        ("SELECT FORMATMESSAGE(1.5)", "E8116.1"),
        ("DECLARE @a money = 1.9; SELECT PARSENAME(@a, 1)", "90"),
        ("DECLARE @a xml = '<a/>'; SELECT OBJECT_ID(@a)", "E257.3"),
        ("SELECT NEWSEQUENTIALID()", "E302.0"),
        ("DECLARE @a varbinary(4) = 0x61; SELECT CHARINDEX(@a, 'abc')", "E257.3"),
        ("DECLARE @a varbinary(4) = 0x02; SELECT CHARINDEX(@a, 0x0102)", "2"),
        ("SELECT CAST(CAST(0x0102 AS binary(4)) AS date)", "0002-05-29"),
        ("DECLARE @x xml = '<a/>'; SELECT CONVERT(varchar(40), @x, 126)", "E6358.1"),
        ("SELECT CAST(0x00 AS xml)", "E9403.1"),
        ("SELECT APPROX_COUNT_DISTINCT(DISTINCT object_id) FROM sys.objects", "E16200.1"),
        ("SELECT VARP(v) FROM (VALUES (1e200)) t(v)", "E8115.2"),
        ("DECLARE @a bigint = 300; SELECT CAST(@a AS tinyint)", "E8115.2"),
        ("DECLARE @a int = 300; SELECT CAST(@a AS tinyint)", "E220.2"),
        ("SELECT CAST(12345 AS char(3)) + '|'", "*  |"),
        ("SELECT CONVERT(varchar(20), CAST(CAST('<a/>' AS xml) AS varbinary(max)), 2)", "FFFE3C0061002F003E00"),
        ("SELECT CAST(CAST('<a/>' AS xml) AS varbinary(4))", "E6354.10"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

/// Every value and error of a batch, in their order.
fn trace(session: &mut Session, sql: &str) -> String {
    session.execute_batch_stream(sql).into_iter().flat_map(|output| match output {
        ExecOutput::ResultSet(set) => set.rows.iter()
            .map(|row| row.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(" ")).collect(),
        ExecOutput::Error(error) => vec![format!("E{}", error.number)],
        _ => vec![],
    }).collect::<Vec<_>>().join(";")
}

#[test]
fn a_thrown_error_ends_the_batch_whatever_its_number() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int PRIMARY KEY); INSERT t VALUES (1)");
    for (body, expected) in [
        ("SELECT 1/0", "E8134"), ("INSERT t VALUES (1)", "E2627"), ("SELECT CAST(300 AS tinyint)", "E220"),
        ("DECLARE @i int = 'z'", "E245"), ("DECLARE @f float = 'z'", "E8114"),
    ] {
        for start in ["", "BEGIN TRAN; "] {
            let sql = format!("{start}BEGIN TRY {body} END TRY BEGIN CATCH THROW END CATCH; SELECT 'after'");
            assert_eq!(trace(&mut s, &sql), expected, "{sql}");
            // Only a conversion error rolls the transaction back.
            let left = if start.is_empty() || matches!(expected, "E245" | "E8114") { "0" } else { "1" };
            assert_eq!(trace(&mut s, "SELECT @@TRANCOUNT; IF @@TRANCOUNT > 0 ROLLBACK"), left, "{sql}");
        }
    }
    assert_eq!(trace(&mut s, "BEGIN TRY SELECT 1/0 END TRY BEGIN CATCH RAISERROR('q', 16, 1) END CATCH; SELECT @@ERROR"), "E50000;0");
    assert_eq!(trace(&mut s, "BEGIN TRY SELECT 1/0 END TRY BEGIN CATCH END CATCH; SELECT @@ERROR"), "0");
}

#[test]
fn a_write_in_a_doomed_transaction_ends_only_the_statement() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int); CREATE TABLE d (a int)");
    let doom = "BEGIN TRAN; BEGIN TRY DECLARE @i int = 'z' END TRY BEGIN CATCH END CATCH; ";
    for (body, expected) in [
        ("INSERT t VALUES (1)", "E3930;3930 1 -1;E3998"),
        ("GRANT SELECT ON t TO public", "E3930;3930 1 -1;E3998"),
        ("CREATE TYPE ty FROM int", "E3930;3930 1 -1;E3998"),
        ("EXEC('INSERT t VALUES (1); SELECT 4')", "E3930;4;0 1 -1;E3998"),
        ("DECLARE @t TABLE (a int); INSERT @t VALUES (1); UPDATE @t SET a = 2; SELECT a FROM @t", "2;0 1 -1;E3998"),
        ("DROP TABLE d", "E3930"),
        ("SELECT * FROM nope", "E208;E3998"),
        ("THROW 50001, 'q', 1", "E50001;E3998"),
    ] {
        assert_eq!(trace(&mut s, &format!("{doom}{body}; SELECT @@ERROR, @@TRANCOUNT, XACT_STATE()")), expected, "{body}");
        assert_eq!(trace(&mut s, "SELECT @@TRANCOUNT"), "0", "{body}");
    }
    assert_eq!(trace(&mut s, &format!("SET XACT_ABORT ON; {doom}INSERT t VALUES (1); SELECT 'after'")), "E3930");
}

#[test]
fn a_trigger_may_end_the_transaction_and_begin_another() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int); CREATE TABLE log (a int)");
    for change in ["COMMIT; BEGIN TRAN", "ROLLBACK; BEGIN TRAN"] {
        run(&mut s, &format!("CREATE OR ALTER TRIGGER w ON t AFTER INSERT AS {change}; INSERT log VALUES (1)"));
        assert_eq!(trace(&mut s, "BEGIN TRAN; INSERT t VALUES (1); SELECT @@TRANCOUNT; COMMIT"), "1", "{change}");
    }
    assert_eq!(trace(&mut s, "SELECT COUNT(*) FROM t; SELECT COUNT(*) FROM log; SELECT @@TRANCOUNT"), "1;2;0");
}

#[test]
fn an_error_of_a_definition_decides_what_happens_to_the_transaction() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int PRIMARY KEY, b int); CREATE TABLE two (a int, n int)");
    // What the client sees, and whether the transaction is still there.
    for (sql, expected) in [
        ("ALTER TABLE two ADD CONSTRAINT p FOREIGN KEY (a) REFERENCES t (b)", "E1776;0"),
        ("CREATE TABLE z (a int, PRIMARY KEY (q))", "E1911;0"),
        ("CREATE TABLE z (a nope)", "E2715;0"),
        ("CREATE TABLE z (a float IDENTITY)", "E2749;0"),
        ("SELECT 1 a, 2 a INTO z", "E2705;0"),
        ("CREATE INDEX i ON two (q)", "E1911;0"),
        ("CREATE TYPE int FROM int", "E219;0"),
        // The text ends, and its caller goes on.
        ("EXEC ('CREATE TABLE z (a nope)')", "E2715;2715;1"),
        ("EXEC ('CREATE TABLE z (a int, PRIMARY KEY (q))')", "E1911;1750;1"),
        ("EXEC ('SELECT 1 FROM')", "E102;102;1"),
        ("BEGIN TRY CREATE TABLE z (a nope) END TRY BEGIN CATCH SELECT 'caught' END CATCH", "E2715;0"),
        ("BEGIN TRY EXEC ('CREATE TABLE z (a nope)') END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH",
            "2715 1;0;1"),
        ("BEGIN TRY CREATE INDEX i ON two (q) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH", "1911 -1;0;0"),
    ] {
        let got = trace(&mut s, &format!("BEGIN TRAN; {sql}; SELECT @@ERROR"));
        let left = trace(&mut s, "SELECT @@TRANCOUNT; IF @@TRANCOUNT > 0 ROLLBACK");
        let got = got.replace(";E3998", "");
        assert_eq!(format!("{got};{left}"), expected, "{sql}");
    }
    // A module that does not compile leaves the transaction alone, unless a column of a view has no name of its own.
    for (sql, expected) in [
        ("CREATE PROC m AS SELECT q FROM t", "E207;1"), ("CREATE PROC m @a nope AS SELECT 1", "E2715;1"),
        ("CREATE VIEW m AS SELECT q FROM t", "E207;1"), ("CREATE VIEW m AS SELECT 1 a, 2 a", "E4506;0"),
        ("CREATE VIEW m AS SELECT 1", "E4511;0"), ("CREATE FUNCTION m() RETURNS TABLE AS RETURN SELECT q FROM t", "E207;1"),
        ("CREATE FUNCTION m() RETURNS @r TABLE (a int, a int) AS BEGIN RETURN END", "E2705;1"),
        ("CREATE FUNCTION m() RETURNS @r TABLE (a nope) AS BEGIN RETURN END", "E2715;1"),
        ("CREATE TRIGGER m ON t AFTER INSERT AS SELECT q FROM t", "E207;1"),
    ] {
        run(&mut s, "BEGIN TRAN");
        let got = trace(&mut s, sql);
        assert_eq!(format!("{got};{}", trace(&mut s, "SELECT @@TRANCOUNT; IF @@TRANCOUNT > 0 ROLLBACK")), expected, "{sql}");
    }
    // A text that does not parse never aborts its caller.
    assert_eq!(trace(&mut s, "SET XACT_ABORT ON; BEGIN TRAN; EXEC ('SELECT 1 FROM'); SELECT @@TRANCOUNT; ROLLBACK; SET XACT_ABORT OFF"), "E102;1");
}

#[test]
fn a_failed_insert_exec_keeps_the_errors_of_the_module() {
    let mut s = session();
    run(&mut s, "CREATE TABLE g (a int)");
    run(&mut s, "CREATE PROC d AS SELECT 1/0; SELECT 1, 2, 3");
    for sql in ["INSERT g EXEC d", "INSERT g EXEC ('EXEC d')", "INSERT g EXEC sp_executesql N'EXEC d'"] {
        assert_eq!(trace(&mut s, sql), "E8134;E213", "{sql}");
    }
}

#[test]
fn a_module_without_a_return_value_reports_its_own_errors_only() {
    let mut s = session();
    run(&mut s, "CREATE PROC own AS SELECT 1/0");
    run(&mut s, "CREATE PROC inner_text AS EXEC ('SELECT 1/0')");
    assert_eq!(trace(&mut s, "DECLARE @r int; EXEC @r = own; SELECT @r"), "E8134;-6");
    assert_eq!(trace(&mut s, "DECLARE @r int; EXEC @r = inner_text; SELECT @r"), "E8134;0");
    assert_eq!(trace(&mut s, "DECLARE @r int = 7; EXEC @r = sp_rename 'nope', 'x'; SELECT @r"), "E15225;1");
    assert_eq!(trace(&mut s, "THROW 51000, 'x', 300"), "E51000");
}

#[test]
fn some_statements_cannot_run_in_a_transaction() {
    let mut s = session();
    for (sql, expected) in [
        ("CREATE DATABASE other", "E226"), ("ALTER DATABASE master SET RECOVERY SIMPLE", "E226"), ("KILL 99", "E6115"),
        ("USE nope", "E911"),
    ] {
        let got = trace(&mut s, &format!("BEGIN TRAN; {sql}"));
        run(&mut s, "IF @@TRANCOUNT > 0 ROLLBACK");
        assert_eq!(got, expected, "{sql}");
    }
}

#[test]
fn an_output_value_that_does_not_convert_ends_the_batch_and_its_transaction() {
    let mut s = session();
    run(&mut s, "CREATE PROC po @o int OUT AS SET @o = 8388600");
    let call = "DECLARE @r smallint = 5; EXEC po @r OUT; SELECT @r";
    assert_eq!(trace(&mut s, call), "E8114");
    assert_eq!(trace(&mut s, &format!("BEGIN TRAN; {call}")), "E8114");
    assert_eq!(trace(&mut s, "SELECT @@TRANCOUNT"), "0");
    let caught = format!("BEGIN TRAN; BEGIN TRY {call} END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH; ROLLBACK");
    assert_eq!(trace(&mut s, &caught), "8114 -1");
}

#[test]
fn small_functions_answer_like_the_server() {
    let mut s = session();
    run(&mut s, "CREATE ROLE rr");
    for (sql, expected) in [
        // A datetime has three digits here, and a datetime2 made from it seven.
        ("DECLARE @d datetime = '2023-06-16 14:30:20.997'; SELECT FORMAT(@d, 'fff'), FORMAT(@d, 'fffffff'), FORMAT(CAST(@d AS datetime2), 'fffffff')",
            "997 9970000 9966667"),
        ("SELECT DATALENGTH(CONVERT(binary(5), '', 2)), DATALENGTH(CONVERT(binary(5), '41', 2)), DATALENGTH(CAST('' AS binary(5)))", "0 5 5"),
        ("SELECT IS_MEMBER('rr'), IS_MEMBER('db_owner'), IS_MEMBER('public'), IS_MEMBER('dbo')", "0 1 1 1"),
        ("SELECT ISNULL(IS_MEMBER('fake'), -1), ISNULL(IS_MEMBER(NULL), -1), ISNULL(IS_ROLEMEMBER('rr', 'nope'), -1)", "-1 -1 -1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_range_of_a_pattern_follows_the_order_of_the_collation() {
    let mut s = session();
    for (value, pattern, collation, expected) in [
        // A range written backwards matches nothing.
        ("'cbc'", "'[c-a]bc'", "Latin1_General_CI_AS", "0 0"), ("'abc'", "'[c-ax]bc'", "Latin1_General_BIN", "0 0"),
        ("'cbc'", "'[^c-a]bc'", "Latin1_General_CI_AS", "1 1"),
        // varchar has a before A in Windows collations, and A before a in SQL collations. nvarchar has one order.
        ("'A'", "'[a-z]'", "SQL_Latin1_General_CP1_CS_AS", "0 0"), ("N'A'", "N'[a-z]'", "SQL_Latin1_General_CP1_CS_AS", "1 1"),
        ("'Z'", "'[a-z]'", "SQL_Latin1_General_CP1_CS_AS", "1 1"), ("N'Z'", "N'[a-z]'", "SQL_Latin1_General_CP1_CS_AS", "0 0"),
        ("'A'", "'[a-z]'", "Latin1_General_CS_AS", "1 1"), ("'a'", "'[A-Z]'", "Latin1_General_CS_AS", "0 0"),
    ] {
        let sql = format!("SELECT CASE WHEN {value} COLLATE {collation} LIKE {pattern} THEN 1 ELSE 0 END, PATINDEX({pattern}, {value} COLLATE {collation})");
        assert_eq!(run(&mut s, &sql), expected, "{sql}");
    }
}

#[test]
fn string_agg_needs_one_group_level_and_one_order() {
    let mut s = session();
    run(&mut s, "CREATE TABLE o (id int, cid int, s varchar(9)); INSERT o VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c')");
    let agg = |order: &str| format!("STRING_AGG(s, ',') WITHIN GROUP (ORDER BY {order})");
    for (items, groups, expected) in [
        (agg("id"), "GROUP BY ROLLUP (cid)", "E8710.1"), ("STRING_AGG(s, ',')".to_owned(), "GROUP BY ROLLUP (cid)", "E8710.1"),
        (agg("id"), "GROUP BY GROUPING SETS ((cid), ())", "E8710.1"), (agg("id"), "GROUP BY GROUPING SETS (())", "a,b,c"),
        (format!("{}, COUNT(DISTINCT s)", agg("id")), "GROUP BY ROLLUP (cid) ORDER BY 1", "a,b 2;a,b,c 3;c 1"),
        (format!("{}, MAX(DISTINCT s)", agg("id")), "GROUP BY ROLLUP (cid)", "E8710.1"),
        (format!("{}, {}", agg("id"), agg("id DESC")), "", "E8711.1"), (format!("{}, {}", agg("cid"), agg("id")), "", "E8711.1"),
        (format!("{}, {}", agg("cid"), agg("cid, id")), "", "a,b,c a,b,c"), (format!("{}, {}", agg("id"), agg("o.id")), "", "a,b,c a,b,c"),
        (format!("{}, (SELECT {} FROM o)", agg("id"), agg("id DESC")), "", "a,b,c c,b,a"),
        (agg("id"), "HAVING STRING_AGG(s, ',') WITHIN GROUP (ORDER BY id DESC) <> ''", "E8711.1"),
    ] {
        let sql = format!("SELECT {items} FROM o {groups}");
        assert_eq!(run(&mut s, &sql), expected, "{sql}");
    }
}

#[test]
fn each_bound_of_between_has_its_own_order() {
    let mut s = session();
    // A hyphen has almost no weight in nvarchar text.
    for (condition, expected) in [
        ("BETWEEN '' AND N'-3.10'", "1"), ("BETWEEN N'' AND '-3.10'", "0"), ("NOT BETWEEN '' AND N'-3.10'", "0"), ("BETWEEN '' AND '-3.10'", "0"),
        ("BETWEEN N'-1' AND N'-3'", "1"),
    ] {
        assert_eq!(run(&mut s, &format!("SELECT CASE WHEN '15/06' {condition} THEN 1 ELSE 0 END")), expected, "{condition}");
    }
    let (date, noon) = ("CAST('2023-12-31' AS date)", "CAST('2023-12-31T12:00:00' AS datetime2)");
    for (value, low, high, expected) in [
        (date, "'2023-12-31T23:59:59'", noon, "1"), (date, noon, "'2023-12-31T23:59:59'", "0"),
        ("'2023-12-31T23:59:59'", date, noon, "0"), ("CAST(1 AS bit)", "'5'", "5", "1"),
    ] {
        assert_eq!(run(&mut s, &format!("SELECT CASE WHEN {value} BETWEEN {low} AND {high} THEN 1 ELSE 0 END")), expected, "{value} {low} {high}");
    }
}

#[test]
fn a_grouping_key_that_other_keys_hold_is_computed_from_them() {
    let mut s = session();
    run(&mut s, "CREATE TABLE o (id int, a int, city varchar(9), n varchar(9)); INSERT o VALUES (1, 1, 'p', 'x'), (2, NULL, NULL, 'y')");
    for (sql, expected) in [
        ("SELECT ISNULL(a, 0) k, COUNT(*) c FROM o GROUP BY ROLLUP (a, ISNULL(a, 0)) ORDER BY 2, 1", "0 1;0 1;1 1;1 1;0 2"),
        ("SELECT a + 1 k, GROUPING(a) g, COUNT(*) c FROM o GROUP BY GROUPING SETS ((a), (a + 1)) ORDER BY 1, 2", "NULL 0 1;NULL 1 1;NULL 1 1;2 0 1"),
        // A conversion to the type of the column is the column.
        ("SELECT a + 1 k, CAST(a AS int) b, COUNT(*) c FROM o GROUP BY GROUPING SETS ((a + 1), (CAST(a AS int))) ORDER BY 1, 2", "NULL NULL 1;NULL NULL 1;NULL NULL 1;2 1 1"),
        // `n` is no key, so the group holds the value of the whole expression.
        ("SELECT city, COALESCE(city, n) k FROM o GROUP BY GROUPING SETS ((city), (COALESCE(city, n))) ORDER BY 1, 2", "NULL NULL;NULL p;NULL y;p NULL"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn round_reads_the_stored_float() {
    let mut s = session();
    for (value, expected) in [
        ("ROUND(2.675e0, 2)", "2.67"), ("ROUND(0.5e0 * 99.99, 2)", "49.99"), ("ROUND(-9.5415e0, 3)", "-9.541"), ("ROUND(0.15e0, 1)", "0.1"),
        ("ROUND(2.5e0, 0)", "3"), ("ROUND(0.125e0, 2)", "0.13"), ("ROUND(8.7e0, 1, 1)", "8.6"), ("ROUND(25e0, -1)", "30"),
        ("ROUND(99.99, 0)", "E8115.2"), ("ROUND(99.94, 1)", "99.90"),
    ] {
        assert_eq!(run(&mut s, &format!("SELECT {value}")), expected, "{value}");
    }
}

#[test]
fn a_replacement_and_a_literal_take_their_type() {
    let mut s = session();
    run(&mut s, "CREATE TABLE o (v varchar(9), m decimal(10, 2)); INSERT o VALUES (NULL, 1)");
    assert_eq!(run(&mut s, "SELECT ISNULL(v, N'\u{130}zmir') + N'!' FROM o"), "Izmir!");
    for (divisor, expected) in [("NULLIF(-1, 0)", "14 6"), ("NULLIF(70000, 0)", "16 8"), ("COALESCE(7, 0)", "14 6"), ("ABS(7)", "21 13")] {
        let sql = format!("SELECT SQL_VARIANT_PROPERTY(m / {divisor}, 'Precision'), SQL_VARIANT_PROPERTY(m / {divisor}, 'Scale') FROM o");
        assert_eq!(run(&mut s, &sql), expected, "{divisor}");
    }
}

/// Each batch with the rows and errors that the server returned.
fn compare(batches: &[(&str, &str)]) {
    let mut s = session();
    for (sql, expected) in batches {
        assert_eq!(run(&mut s, sql), *expected, "{sql}");
    }
}

#[test]
fn conversions_in_joins_follow_the_binder() {
    compare(&[
        (
            "CREATE TABLE a (id int); CREATE TABLE b (aid int, dt datetime, mo money, n nvarchar(9), vb varbinary(5)); INSERT a VALUES (1), (2); INSERT b VALUES (1, '2024-01-02T03:04:05', 3.5, N'x', 0x0102), (2, NULL, NULL, NULL, NULL)",
            "",
        ),
        ("SELECT COUNT(*) FROM a JOIN b ON a.id = b.aid WHERE COALESCE(b.dt, '2024-01-01') = '20240101'", "1"),
        ("SELECT a.id, LEN(b.mo), LEN(b.dt), REPLACE(b.mo, '5', '6') FROM a JOIN b ON a.id = b.aid ORDER BY 1", "1 4 19 3.60;2 NULL NULL NULL"),
        ("SELECT a.id FROM a JOIN b ON a.id = b.aid WHERE b.n >= 0x01", "1"),
        ("SELECT a.id, CHARINDEX('b', b.vb) FROM a JOIN b ON a.id = b.aid ORDER BY 1", "1 0;2 NULL"),
    ]);
}

#[test]
fn binary_values_take_the_type_beside_them() {
    compare(&[
        (
            "CREATE TABLE b (id int, ti tinyint, si smallint, vb varbinary(5), bb binary(4)); INSERT b VALUES (1, 7, 7, 0x0107, 0x01), (2, 0, 0, 0x, 0x02)",
            "",
        ),
        ("SELECT id FROM b WHERE ti = vb ORDER BY id", "1;2"),
        ("SELECT id FROM b WHERE si = bb ORDER BY id", "2"),
        ("SELECT id FROM b WHERE bb IN (SELECT ti FROM b) ORDER BY id", "1;2"),
        ("DECLARE @t tinyint = 7; SELECT id FROM b WHERE @t = vb", ""),
        ("SELECT id FROM b WHERE bb IN (0x01, 0x03)", "1"),
        ("SELECT id FROM b WHERE bb NOT BETWEEN 0x01 AND 0x0100", "2"),
        ("SELECT CASE bb WHEN 0x02 THEN 1 ELSE 0 END, NULLIF(vb, 0x010700) FROM b ORDER BY id", "0 NULL;1 0x"),
        ("SELECT id FROM b WHERE bb < N'x' ORDER BY id", "1;2"),
    ]);
}

#[test]
fn nul_has_no_weight_in_national_text() {
    compare(&[
        (
            "SELECT CASE WHEN N'x' > NCHAR(0) THEN 1 ELSE 0 END, CASE WHEN N'' = NCHAR(0) THEN 1 ELSE 0 END, CASE WHEN N'a' + NCHAR(0) = N'a' THEN 1 ELSE 0 END",
            "1 1 1",
        ),
    ]);
}

#[test]
fn the_rows_of_values_share_a_type_before_the_table_converts_them() {
    compare(&[
        ("CREATE TABLE t (n int IDENTITY, d decimal(9, 2), dt datetime, v varchar(20))", ""),
        ("INSERT t (d) VALUES (1), ('7.5')", "E245.1"),
        ("INSERT t (d) VALUES ('7.5'), (0x31)", ""),
        ("INSERT t (dt) VALUES (1), ('01')", ""),
        ("INSERT t (dt) VALUES (1), ('2024-01-01')", "E245.1"),
        ("INSERT t (dt) VALUES (1.5), (CAST('2024-01-02' AS date))", "E206.2"),
        ("INSERT t (v) VALUES (1), (1.5)", ""),
        ("SELECT d, dt, v FROM t ORDER BY n", "7.50 NULL NULL;1.00 NULL NULL;NULL 1900-01-02 00:00:00 NULL;NULL 1900-01-02 00:00:00 NULL;NULL NULL 1.0;NULL NULL 1.5"),
    ]);
}

#[test]
fn arguments_of_exec_are_constants_and_names() {
    compare(&[
        (
            "CREATE PROCEDURE p @a sql_variant = NULL AS SELECT @a, SQL_VARIANT_PROPERTY(@a, 'BaseType'), SQL_VARIANT_PROPERTY(@a, 'MaxLength')",
            "",
        ),
        ("EXEC p 'ab'", "ab varchar 2"),
        ("EXEC p 1.50", "1.50 numeric 5"),
        ("EXEC p $2", "2.0000 money 8"),
        ("EXEC p -3", "-3 int 4"),
        ("EXEC p 1+1", "E102.1"),
        ("EXEC p (1)", "E102.1"),
        ("EXEC p @a = 0x01", "0x01 varbinary 1"),
    ]);
}

#[test]
fn reseed_of_a_table_without_rows_gives_the_value_itself() {
    compare(&[
        ("CREATE TABLE t (n int IDENTITY(1, 1), a int)", ""),
        ("DBCC CHECKIDENT('t', RESEED, 5) WITH NO_INFOMSGS; INSERT t (a) VALUES (1); SELECT n FROM t", "5"),
        (
            "DBCC CHECKIDENT('t', RESEED, 5) WITH NO_INFOMSGS; INSERT t (a) VALUES (2); SELECT n FROM t ORDER BY a",
            "5;6",
        ),
    ]);
}

#[test]
fn the_first_bad_row_decides_the_error_of_an_insert() {
    compare(&[
        (
            "CREATE TABLE f (id int PRIMARY KEY); INSERT f VALUES (1); CREATE TABLE c (id int IDENTITY PRIMARY KEY, k int UNIQUE, f int REFERENCES f, a tinyint CHECK (a < 100))",
            "",
        ),
        ("INSERT c (k, f, a) VALUES (1, 1, 1), (2, 9, 1), (1, 1, 200)", "E547.0"),
        ("INSERT c (k, f, a) VALUES (1, 1, 1), (1, 1, 1), (2, 9, 1)", "E2627.1"),
        ("INSERT c (k, f, a) VALUES (1, 9, 1), (1, 1, 300)", "E547.0"),
        ("SELECT COUNT(*) FROM c", "0"),
    ]);
}

#[test]
fn begin_try_resets_the_last_error() {
    compare(&[
        ("SELECT 1 / 0", "E8134.1"),
        ("BEGIN TRY SELECT @@ERROR END TRY BEGIN CATCH END CATCH", "0"),
        ("SELECT 1 / 0; BEGIN TRY SELECT @@ERROR END TRY BEGIN CATCH END CATCH", "E8134.1;0"),
    ]);
}

#[test]
fn a_failed_source_of_insert_exec_uses_no_identity() {
    compare(&[
        ("CREATE TABLE t (n int IDENTITY, a int)", ""),
        ("CREATE PROCEDURE bad AS SELECT 1; SELECT 1 / 0", ""),
        ("CREATE PROCEDURE good AS SELECT 5", ""),
        (
            "BEGIN TRY INSERT t EXEC bad END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; INSERT t EXEC good; SELECT n, a FROM t",
            "8134;1 5",
        ),
    ]);
}

#[test]
fn types_of_text_and_binary_branches() {
    compare(&[
        (
            "CREATE TABLE b (c char(5), vb varbinary(5), bb binary(4), m money); INSERT b VALUES ('ab', 0x6162, 0x61, 1)",
            "",
        ),
        (
            "SELECT SQL_VARIANT_PROPERTY(CASE WHEN m = 2 THEN c ELSE vb END, 'BaseType'), SQL_VARIANT_PROPERTY(CASE WHEN m = 2 THEN c ELSE bb END, 'BaseType') FROM b",
            "varchar char",
        ),
        ("SELECT CASE WHEN m = 1 THEN 'x' ELSE m END FROM b", "E235.0"),
    ]);
}

#[test]
fn numbers_and_bytes_convert_to_text_as_on_the_server() {
    let mut s = session();
    for (value, expected) in [
        ("CAST(100.0025e0 AS varchar(30))", "100.003"), ("CAST(0.1234565e0 AS varchar(30))", "0.123457"), ("CAST(1234565e0 / 10 AS varchar(30))", "123457"),
        ("CAST(CAST(100000.5e0 AS real) AS varchar(30))", "100001"), ("CONVERT(varchar(40), 64.20005e0, 2)", "6.420005000000001e+001"),
        ("CONVERT(varchar(20), CONVERT(binary(3), '  ', 2), 1)", "0x000000"), ("CONVERT(varchar(20), CONVERT(binary(3), '', 2), 1)", "0x"),
        ("CAST(CAST(-0.0049 AS money) AS varchar(20))", "-0.00"), ("CONVERT(varchar(20), CAST(-0.0049 AS money), 2)", "-0.0049"),
        ("CAST(CAST(0 AS money) * -1 AS varchar(20))", "0.00"),
        ("CAST(1e0 / 3 AS varchar(30))", "0.333333"), ("CAST(999999.5e0 AS varchar(30))", "1e+006"),
    ] {
        assert_eq!(run(&mut s, &format!("SELECT {value}")), expected, "{value}");
    }
}

#[test]
fn a_caught_constraint_error_reports_no_rows() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int CHECK (a < 5))");
    for option in ["OFF", "ON"] {
        let sql = format!("SET XACT_ABORT {option}; BEGIN TRY INSERT t VALUES (9) END TRY BEGIN CATCH END CATCH");
        let counts = s.execute_batch_stream(&sql).into_iter().filter(|o| matches!(o, ExecOutput::RowCount { count: 0, .. })).count();
        assert_eq!(counts, 1, "{sql}");
    }
}

/// National text has an order in which some characters equal two letters.
#[test]
fn letters_of_national_text_equal_the_characters_for_them() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (i int PRIMARY KEY, n nvarchar(20), v varchar(20));
        INSERT t VALUES (1, N'straße', 'straße'), (2, N'strasse', 'strasse'), (3, N'æb', 'æb'), (4, N'aeb', 'aeb')");
    compare(&[
        ("SELECT IIF(N'ß' = N'ss', 1, 0), IIF(N'æ' = N'AE', 1, 0), IIF('ß' = 'ss', 1, 0)", "1 1 0"),
        ("SELECT REPLACE(N'straße', N'ss', N'_'), REPLACE(N'strasse', N'ß', N'_'), REPLACE(N'aßssb', N's', N'x')", "stra_e stra_e aßxxb"),
        ("SELECT CHARINDEX(N'ss', N'straße'), CHARINDEX(N'ae', N'æb'), CHARINDEX(N's', N'ß')", "5 1 0"),
        ("SELECT IIF(N'ß' LIKE N'ss', 1, 0), IIF(N'ß' LIKE N's%', 1, 0), CHECKSUM(N'ß') - CHECKSUM(N'ss')", "1 0 0"),
    ]);
    for (sql, expected) in [
        ("SELECT i FROM t WHERE n = N'STRASSE' ORDER BY i", "1;2"),
        ("SELECT i FROM t WHERE v = 'STRASSE' ORDER BY i", "2"),
        ("SELECT i FROM t WHERE n LIKE N'%ß%' ORDER BY i", "1;2"),
        ("SELECT COUNT(*) FROM t GROUP BY n", "2;2"),
        ("SELECT COUNT(*) FROM t GROUP BY v", "1;1;1;1"),
        ("SELECT COUNT(*) FROM (SELECT DISTINCT n FROM t) x", "2"),
        ("SELECT COUNT(*) FROM (SELECT v FROM t WHERE i = 1 UNION SELECT n FROM t WHERE i = 2) x", "1"),
        ("CREATE UNIQUE INDEX u ON t (n)", "E1505"),
    ] {
        assert_eq!(trace(&mut s, sql), expected, "{sql}");
    }
}

/// Each value of a list meets the date by the types of these two, and text has seven digits.
#[test]
fn dates_meet_text_and_mixed_lists_by_pairs() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (i int PRIMARY KEY, sd smalldatetime, d date, d2 datetime2(0), t0 time(0), z datetimeoffset(0));
        INSERT t VALUES (1, '2024-01-01', '2023-12-31', '2024-01-01T10:00:00', '10:00:00', '2024-01-01T10:00:00+00:00'),
            (2, '2023-12-31T23:59:00', '2024-01-01', '2024-01-01T10:00:01', '10:00:01', '2024-01-01T10:00:01+00:00')");
    for (sql, expected) in [
        ("SELECT i FROM t WHERE sd IN ('20231231 23:59:59', CAST('2024-02-29T13:45:10.123' AS datetime)) ORDER BY i", "1"),
        ("SELECT i FROM t WHERE d IN ('20231231 23:59:59', CAST('2024-01-01T10:30:00' AS smalldatetime)) ORDER BY i", "1"),
        ("SELECT CASE d WHEN '20231231 23:59:59' THEN 1 WHEN CAST('2024-01-01' AS datetime) THEN 2 END FROM t ORDER BY i", "1;2"),
        ("SELECT i FROM t WHERE d2 = '2024-01-01T10:00:00' ORDER BY i", "1"),
        ("SELECT i FROM t WHERE d2 = '2024-01-01T10:00:00.4' ORDER BY i", ""),
        ("SELECT i FROM t WHERE d2 < '2024-01-01T10:00:00.4' ORDER BY i", "1"),
        ("SELECT i FROM t WHERE t0 = '10:00:00' ORDER BY i", "1"),
        ("SELECT i FROM t WHERE t0 < '10:00:00.4' ORDER BY i", "1"),
        ("SELECT i FROM t WHERE z IN ('2024-01-01T10:00:00.4', NULL) ORDER BY i", ""),
        ("SELECT i FROM t WHERE z < '2024-01-01T10:00:00.4' ORDER BY i", "1"),
    ] {
        assert_eq!(trace(&mut s, sql), expected, "{sql}");
    }
}

/// The sign of a zero depends on how near the number is to the place of the rounding.
#[test]
fn a_float_zero_keeps_its_sign() {
    compare(&[
        ("DECLARE @a float = -3; SELECT ROUND(@a, -1), ROUND(@a, -1, 1), ROUND(@a, -2)", "0 0 0"),
        ("DECLARE @a float = -5; SELECT ROUND(@a, -1, 1), ROUND(@a, -2)", "-0 0"),
        ("DECLARE @a float = -49; SELECT ROUND(@a, -2), ROUND(@a, -2, 1), ROUND(@a, -3)", "-0 -0 0"),
        ("DECLARE @a float = -0.05; SELECT ROUND(@a, 1, 1), ROUND(@a, 0), ROUND(@a, 0, 1)", "-0 0 0"),
        ("DECLARE @a float = 0; SELECT -@a, -(-@a), 0 - @a, ABS(-@a), IIF(-@a = @a, 1, 0)", "-0 0 0 0 1"),
        ("DECLARE @a float = 0; SELECT CAST(-@a AS varchar(9)), CONVERT(varchar(30), @a, 1), CONVERT(varchar(30), -@a, 2)", "-0 0.0000000e+000 -0.000000000000000e+000"),
        ("SET ANSI_WARNINGS OFF; SET ARITHABORT OFF; SELECT COUNT(1/0) FROM sys.schemas WHERE schema_id = 1", "0"),
    ]);
}

/// A join has its own evaluator, and computed text has no collation of a column there.
#[test]
fn computed_text_of_a_join_has_the_order_of_its_inputs() {
    let mut s = session();
    run(&mut s, "CREATE TABLE c (id int PRIMARY KEY, city nvarchar(20), v varchar(20), t varchar(20) COLLATE Turkish_CI_AS);
        INSERT c VALUES (1, N'İzmir', 'a-b', 'x'), (2, N'Köln', 'ab', 'y'), (3, N'zed', 'a c', 'z'), (4, N'ızgara', 'z', 'w')");
    let from = "FROM c a FULL JOIN c d ON a.id = d.id LEFT JOIN c e ON e.id = d.id";
    for (sql, expected) in [
        (format!("SELECT a.id {from} WHERE 'open' BETWEEN 'a' AND a.city"), "3"),
        (format!("SELECT a.id {from} WHERE 'OPEN' NOT BETWEEN 'a' AND a.city ORDER BY 1"), "1;2;4"),
        (format!("SELECT a.id {from} ORDER BY IIF(a.id > 2, a.city, d.city)"), "4;1;2;3"),
        (format!("SELECT MIN(a.id) {from} GROUP BY UPPER(a.city) ORDER BY UPPER(a.city)"), "4;1;2;3"),
        (format!("SELECT MAX(CASE WHEN a.id > 2 THEN a.city ELSE d.city END) {from}"), "zed"),
        (format!("SELECT COUNT(*) {from} JOIN c f ON UPPER(a.t) = f.v"), "E468"),
    ] {
        assert_eq!(trace(&mut s, &sql), expected, "{sql}");
    }
}

#[test]
fn the_text_after_a_syntax_error_is_checked() {
    let errors = |sql: &str| {
        let mut next = session().execute_batch(sql).err();
        std::iter::from_fn(|| {
            let mut error = next.take()?;
            next = error.trailing_info.take().map(|e| *e);
            Some(error.number)
        }).collect::<Vec<_>>()
    };
    for (sql, expected) in [
        ("SELECT 1) SELECT 2)", &[102][..]),
        ("SELECT 1) SELECT 2, 3)", &[102, 102]),
        ("SELECT 1 + SELECT 2 + SELECT 3 +", &[156, 156, 102]),
        ("SELECT 1 + CREATE PROC p AS SELECT 1", &[156, 111]),
        ("SELECT 1 CREATE PROC p AS SELECT 1) SELECT 2 SELECT 3 +", &[111, 102]),
        ("SELECT 1 CREATE PROC p AS )", &[102]),
        ("SELECT FROM t CREATE FUNCTION f() RETURNS int AS BEGIN RETURN 1 END", &[156, 111, 178]),
        ("foo bar baz CREATE VIEW v AS SELECT 1 a", &[102, 111]),
        ("# x CREATE PROC p AS SELECT 1", &[156]),
        ("IF 1=1 BEGIN SELECT 1) SELECT 2 END SELECT 3)", &[102, 102]),
        ("BEGIN ) SELECT 1 a END", &[102, 102]),
        ("BEGIN SELECT + ) SELECT 1 a, 2 b END", &[102]),
        ("DECLARE @a int = ) SELECT @a", &[102, 137]),
        ("DECLARE @a int SELECT 1) SELECT @a, @b", &[102, 137]),
        ("SELECT @a) SELECT @b", &[137, 137]),
        ("PRINT @u PRINT 1 +", &[137, 102]),
        ("SELECT 1) WITH a AS (SELECT 1 b) SELECT * FROM a )", &[102, 319, 102]),
        ("SELECT 1) BREAK", &[102, 135]),
        ("SELECT 1) SELECT 'abc", &[102, 105]),
        ("SELECT 1 + /* x", &[113, 102]),
        ("DECLARE x int SELECT 2 +", &[155, 102]),
        ("DECLARE @a decimal(50,1)", &[2717]),
        ("DECLARE @a float(60)", &[2750]),
        ("CREATE TABLE t(a decimal(50,60))", &[183]),
    ] {
        assert_eq!(errors(sql), expected, "{sql}");
    }
    compare(&[("SELECT SQL_VARIANT_PROPERTY(CAST(1 AS decimal(50)), 'Precision')", "38"), ("CREATE TABLE #1(a int) INSERT #1 VALUES(1) SELECT a # FROM #1", "1")]);
}

#[test]
fn table_hints_have_a_grammar_and_can_conflict() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int PRIMARY KEY, b int)");
    for (sql, expected) in [
        ("SELECT * FROM t WITH (NOLOCK, NOWAIT)", ""),
        ("SELECT * FROM t (NOLOCK) x JOIN t y WITH (UPDLOCK HOLDLOCK) ON 1 = 0", ""),
        ("SELECT * FROM t WITH (INDEX (1), FORCESEEK (1 (a)))", ""),
        ("UPDATE x SET b = 1 FROM t x WITH (NOLOCK)", ""),
        ("SELECT * FROM t WITH (foo)", "E321.1"),
        ("SELECT * FROM t WITH ()", "E102.1"),
        ("SELECT * FROM t WITH (NOLOCK,)", "E102.1"),
        ("SELECT * FROM t WITH (NOLOCK, ROWLOCK, foo)", "E1047.1"),
        ("SELECT * FROM t WITH (TABLOCK, PAGLOCK)", "E1047.1"),
        ("SELECT * FROM t WITH (HOLDLOCK, READCOMMITTED)", "E1047.1"),
        ("UPDATE t WITH (NOLOCK) SET b = 1", "E1065.1"),
        ("DELETE t WITH (FORCESEEK)", "E10724.1"),
        ("INSERT t WITH (READPAST) VALUES (1, 1)", "E4102.1"),
        ("DELETE FROM t (NOLOCK)", "E102.1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_row_has_to_fit_in_a_page() {
    let mut s = session();
    for (sql, expected) in [
        ("CREATE TABLE r1 (a char(8000), b char(53))", ""),
        ("CREATE TABLE r2 (a char(8000), b char(54))", "E1701.1"),
        ("CREATE TABLE #r (a nchar(4000), b nchar(100))", "E1701.1"),
        ("DECLARE @t TABLE (a char(8000), b char(100))", "E1701.1"),
        ("CREATE TYPE ry AS TABLE (a char(8000), b char(100))", "E1701.1"),
        ("ALTER TABLE r1 ADD c int", "E1701.1"),
        ("ALTER TABLE r1 ADD c varchar(100)", ""),
        ("BEGIN TRY CREATE TABLE r2 (a char(8000), b char(100)) END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH", "1701"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn words_that_only_some_places_take() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int, b int)");
    for (sql, expected) in [
        ("SELECT [abs](1)", "E102.1"),
        ("SELECT abs(default)", "E156.1"),
        ("SELECT CAST(1)", "E1035.10"),
        ("SELECT 1 a FOR XML PATH(NULL)", "E156.1"),
        ("SELECT 1 a FOR JSON PATH, ROOT()", "E102.1"),
        ("SELECT * FROM t UNPIVOT (v FOR n IN (a, b))", "E102.1"),
        ("INSERT t VALUES ()", "E102.1"),
        ("CREATE INDEX i ON t (a) WHERE a BETWEEN 1 AND 2", "E156.1"),
        ("CREATE INDEX i ON t (a) WHERE a = 1 OR a = 2", "E156.1"),
        ("CREATE INDEX i ON t (a) WHERE a = b", "E10735.1"),
        ("CREATE INDEX i ON t (a) WHERE a IS NOT NULL AND b IN (1, 2)", ""),
        ("SET LOCK_TIMEOUT 2147483648", "E102.3"),
        ("SET ROWCOUNT 2147483648", "E1080.1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_date_part_is_checked_where_it_is_written() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int, b int)");
    for (sql, expected) in [
        ("IF 1 = 0 SELECT DATEPART(foo, 1)", "E155.1"),
        ("CREATE PROCEDURE p AS SELECT DATEPART(foo, 1)", "E155.1"),
        ("BEGIN TRY SELECT DATEPART(foo, 1) END TRY BEGIN CATCH SELECT 1 END CATCH", "E155.1"),
        ("SELECT DATEPART(t.a, 1) FROM t", "E155.1"),
        ("SELECT DATEPART(foo, 1) FROM nope", "E155.1"),
        ("SELECT DATEPART(foo, @u)", "E137.2"),
        ("SELECT DATEPART('day', 1)", "E1023.1"),
        ("SELECT DATEPART(foo)", "E174.1"),
        ("SELECT DATEPART([day], '20240203')", "3"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_star_needs_a_table_of_the_query() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int, b int); INSERT t VALUES (1, 2)");
    for (sql, expected) in [
        ("SELECT x.* FROM t", "E107.1"),
        ("SELECT 1 a SELECT x.* FROM t", "E107.1"),
        ("DELETE t OUTPUT t.* FROM t", "E107.1"),
        ("DELETE x OUTPUT x.* FROM t x", "E107.1"),
        ("INSERT t OUTPUT deleted.* VALUES (1, 1)", "E107.1"),
        ("DELETE nope OUTPUT x.*", "E208.1"),
        ("SELECT y.* FROM t x CROSS APPLY (SELECT x.*) y", "1 2"),
        ("SELECT y.* FROM t x CROSS APPLY (SELECT * FROM (SELECT x.*, 5 AS z) k) y", "1 2 5"),
        ("SELECT (SELECT x.* FOR JSON PATH) FROM t x", "[{\"a\":1,\"b\":2}]"),
        ("SELECT 7 FROM t x WHERE EXISTS (SELECT x.* FROM t y WHERE y.a = x.a)", "7"),
        ("SELECT (SELECT x.*) FROM t x", "E116.1"),
        ("UPDATE t SET a = 3 OUTPUT inserted.*", "3 2"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_check_of_a_column_and_the_names_of_xml() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (a int, b int)");
    for (sql, expected) in [
        ("DECLARE @t TABLE (a int, b int CHECK (a > 0))", "E8141.0"),
        ("CREATE TABLE #z (a int, b int CHECK (a > 0))", "E8141.0"),
        ("CREATE TYPE ty AS TABLE (a int, b int CHECK (a > 0))", "E8141.0"),
        ("DECLARE @t TABLE (a int, b int, CHECK (a > 0)) SELECT 1", "1"),
        ("SELECT 1 a FOR XML RAW('e n')", "E6850.1"),
        ("SELECT 1 a FOR XML RAW('a:b')", "E6846.4"),
        ("SELECT 1 a FOR XML PATH('a'), ROOT('b c')", "E6850.1"),
        ("SELECT 1 a FOR XML RAW, ROOT('')", "E6861.1"),
        ("WITH XMLNAMESPACES ('u' AS p) SELECT 1 a FOR XML RAW('p:b')", "<p:b xmlns:p=\"u\" a=\"1\"/>"),
        ("ALTER TABLE nope DISABLE TRIGGER x", "E4902.1"),
        ("ALTER TABLE t DISABLE TRIGGER x", "E4920.0"),
        ("DISABLE TRIGGER x ON nope", "E1088.21"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_function_body_does_not_capture_the_tables_of_its_caller() {
    let mut s = session();
    run(&mut s, "CREATE TABLE c (id int PRIMARY KEY, name varchar(20)); INSERT c VALUES (1, 'a'), (2, 'b'), (3, 'c')");
    for sql in [
        "CREATE FUNCTION f1 (@p int) RETURNS TABLE AS RETURN SELECT * FROM c WHERE id = @p",
        "CREATE FUNCTION f2 (@p int) RETURNS TABLE AS RETURN SELECT x.* FROM c CROSS APPLY (SELECT c.name, c.id) x WHERE x.id = @p",
        "CREATE FUNCTION f3 (@p int) RETURNS TABLE AS RETURN SELECT c.id FROM c CROSS APPLY f1(@p) g WHERE g.id = c.id",
        "CREATE FUNCTION f4 (@p int) RETURNS TABLE AS RETURN WITH q AS (SELECT * FROM c WHERE c.id >= @p) SELECT COUNT(*) n FROM q",
        "CREATE FUNCTION f5 (@p int) RETURNS TABLE AS RETURN SELECT TOP (@p) c.id FROM c ORDER BY c.id",
        "CREATE FUNCTION f6 (@p int) RETURNS TABLE AS RETURN SELECT (SELECT c.id FROM c WHERE c.id = @p FOR JSON AUTO) j",
        "CREATE FUNCTION s1 (@p int) RETURNS int AS BEGIN RETURN (SELECT COUNT(*) FROM c WHERE c.id <= @p) END",
    ] {
        assert_eq!(run(&mut s, sql), "", "{sql}");
    }
    for (sql, expected) in [
        ("SELECT c.id, f.* FROM c CROSS APPLY f1(c.id) f ORDER BY 1", "1 1 a;2 2 b;3 3 c"),
        ("SELECT id, (SELECT COUNT(*) FROM f1(id)) FROM c ORDER BY 1", "1 1;2 1;3 1"),
        ("SELECT x.id, f.name FROM c x CROSS APPLY f2(x.id) f ORDER BY 1", "1 a;2 b;3 c"),
        ("SELECT c.id, f.id FROM c CROSS APPLY f3(c.id) f ORDER BY 1", "1 1;2 2;3 3"),
        ("SELECT c.id, f.n FROM c CROSS APPLY f4(c.id) f ORDER BY 1", "1 3;2 2;3 1"),
        ("SELECT c.id, f.id FROM c CROSS APPLY f5(c.id) f WHERE c.id < 3 ORDER BY 1, 2", "1 1;2 1;2 2"),
        ("SELECT f.j FROM c CROSS APPLY f6(c.id) f WHERE c.id = 2", "[{\"id\":2}]"),
        ("SELECT id, dbo.s1(id), dbo.s1(c.id) FROM c ORDER BY 1", "1 1 1;2 2 2;3 3 3"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_function_with_a_query_can_stand_where_a_query_cannot() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (id int PRIMARY KEY); INSERT t VALUES (1), (2), (3)");
    run(&mut s, "CREATE FUNCTION h (@id int) RETURNS int AS BEGIN RETURN (SELECT COUNT(*) FROM t WHERE id <= @id) % 2 END");
    for (sql, expected) in [
        ("SELECT dbo.h(id), COUNT(*) FROM t GROUP BY dbo.h(id) ORDER BY 1", "0 1;1 2"),
        ("SELECT dbo.h(id), COUNT(*) FROM t GROUP BY ROLLUP (dbo.h(id)) ORDER BY 1", "NULL 3;0 1;1 2"),
        ("SELECT SUM(dbo.h(id)), COUNT(DISTINCT dbo.h(t.id)) FROM t", "2 2"),
        ("CREATE TABLE d (id int, a int DEFAULT dbo.h(3), b AS dbo.h(id), CHECK (dbo.h(id) >= 0))", ""),
        ("INSERT d (id) VALUES (1), (2) SELECT * FROM d ORDER BY id", "1 1 1;2 1 0"),
        ("INSERT d (id) OUTPUT dbo.h(inserted.id) VALUES (1)", "E345.1"),
        ("WITH t AS (SELECT id FROM t) SELECT * FROM t", "E252.1"),
        ("WITH t AS (SELECT id FROM t UNION ALL SELECT 1) SELECT * FROM t", "E246.1"),
        ("WITH t AS (SELECT id FROM dbo.t) SELECT COUNT(*) FROM t", "3"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_star_of_an_outer_table_means_the_nearest_table_of_that_name() {
    let mut s = session();
    run(&mut s, "CREATE TABLE a (id int, x int); INSERT a VALUES (1, 7), (2, 8)");
    run(&mut s, "CREATE VIEW v AS SELECT q.n id FROM (SELECT t.id n FROM a t) q CROSS APPLY (SELECT q.*) w");
    run(&mut s, "CREATE FUNCTION f (@i int) RETURNS TABLE AS RETURN SELECT @i + 100 AS n");
    for (sql, expected) in [
        ("SELECT (SELECT MIN(v.id) FROM v) FROM v q", "1;1"),
        ("SELECT q.x, (SELECT SUM(w.n) FROM (SELECT t.id n FROM a t) q CROSS APPLY (SELECT q.*) w) FROM a q ORDER BY 1", "7 3;8 3"),
        ("SELECT q.x, (SELECT SUM(w.x) FROM a t CROSS APPLY (SELECT q.*) w) FROM a q ORDER BY 1", "7 14;8 16"),
        ("SELECT q.x, w.* FROM a q CROSS APPLY (SELECT TOP 1 q.* FROM f(q.id) q) w ORDER BY 1", "7 101;8 102"),
        ("SELECT q.x FROM a q WHERE EXISTS (SELECT q.* FROM f(1) q WHERE q.n = 101) ORDER BY 1", "7;8"),
        ("CREATE TABLE inserted (n int); INSERT inserted OUTPUT inserted.* VALUES (5)", "5"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn zeros_at_the_end_of_a_binary_do_not_make_a_group_and_are_not_lost() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (id int, b varbinary(8)); INSERT t VALUES (1, 0x41), (2, 0x4100), (3, 0x42)");
    for (sql, expected) in [
        ("SELECT COUNT(*) FROM t GROUP BY b ORDER BY 1", "1;2"),
        ("SELECT COUNT(DISTINCT b), COUNT(b) FROM t", "2 3"),
        ("SELECT id, COUNT(*) OVER (PARTITION BY b) FROM t ORDER BY id", "1 2;2 2;3 1"),
        ("DECLARE @a binary(4) = 0x0102; SELECT DATALENGTH(NULLIF(@a, 0x41)), DATALENGTH(NULLIF(b, 0x01)) FROM t WHERE id = 2", "4 2"),
        ("DECLARE @a binary(4) = 0x0102; SELECT ISNULL(DATALENGTH(NULLIF(@a, 0x0102)), -1)", "-1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn distinct_over_the_primary_key_needs_no_other_columns() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (id int PRIMARY KEY, a int, b int); CREATE INDEX ix ON t (a); INSERT t VALUES (1, 3, 1), (2, 2, 1)");
    for (sql, expected) in [
        ("SELECT COUNT(*) FROM (SELECT DISTINCT id FROM t) q", "2"),
        ("SELECT DISTINCT id FROM t ORDER BY id", "1;2"),
        ("SELECT DISTINCT id FROM t ORDER BY a", "E145.1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
    assert!(!run(&mut s, "SELECT DISTINCT id FROM t").contains('E'));
}

#[test]
fn a_with_after_a_statement_needs_a_semicolon() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (id int, a int); INSERT t VALUES (1, 2)");
    for (sql, expected) in [
        ("SELECT 1; WITH c AS (SELECT 2 a) SELECT * FROM c", "1;2"),
        ("SELECT 1 WITH c AS (SELECT 2 a) SELECT * FROM c", "E319.1"),
        ("BEGIN ; END", "E102.1"),
        ("IF 1 = 1 ; SELECT 1", "E102.1"),
        ("WITH c AS (SELECT 1 a) SELECT 1", "E422.4"),
        ("(SELECT id FROM t ORDER BY id)", "E156.1"),
        ("INSERT t (SELECT 3, 4)", "E156.1"),
        ("INSERT t (id, a) (SELECT 3, 4); SELECT COUNT(*) FROM t", "2"),
    ] {
        assert_eq!(run(&mut s, sql).split(';').next().unwrap(), expected.split(';').next().unwrap(), "{sql}");
    }
}

#[test]
fn a_write_that_a_view_cannot_take_stops_the_batch() {
    let mut s = session();
    for sql in [
        "CREATE TABLE t (id int, a int); INSERT t VALUES (1, 2)",
        "CREATE VIEW computed AS SELECT id, a + 1 z FROM t",
        "CREATE VIEW united AS SELECT id FROM t UNION SELECT a FROM t",
        "CREATE VIEW everything AS SELECT id FROM t UNION ALL SELECT a FROM t",
        "CREATE VIEW without AS SELECT id FROM t EXCEPT SELECT a FROM t",
    ] {
        assert_eq!(run(&mut s, sql), "", "{sql}");
    }
    for (sql, expected) in [
        ("SELECT 1; UPDATE computed SET z = 1", "E4406.1"),
        ("SELECT 1; UPDATE united SET id = 1", "E4406.1"),
        ("SELECT 1; DELETE united", "E4426.1"),
        ("SELECT 1; UPDATE without SET id = 1", "E4403.1"),
        ("SELECT 1; UPDATE everything SET id = 1", "E4442.7"),
        ("CREATE PROC p AS UPDATE computed SET z = 1", ""),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn every_column_of_a_derived_table_needs_a_name() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (id int, a int)");
    for (sql, expected) in [
        ("SELECT * FROM (SELECT 1 a, 2 a) q", "E8156.1"),
        ("INSERT t SELECT * FROM (SELECT 1, 2) q", "E8155.2"),
        ("WITH c AS (SELECT 1, 2) INSERT t SELECT * FROM c", "E8155.2"),
        ("INSERT t SELECT 1, 2; SELECT COUNT(*) FROM t", "1"),
    ] {
        assert!(run(&mut s, sql).starts_with(expected), "{sql}");
    }
}

#[test]
fn a_variant_keeps_the_type_of_the_value_it_takes() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (id int, m money, b bit, c char(4), sv sql_variant); INSERT t VALUES (1, 1.5, 1, 'ab', NULL)");
    run(&mut s, "CREATE FUNCTION f() RETURNS sql_variant AS BEGIN DECLARE @v sql_variant; SELECT @v = m FROM t; RETURN @v END");
    for (sql, expected) in [
        ("SELECT SQL_VARIANT_PROPERTY(ISNULL(sv, m), 'BaseType'), SQL_VARIANT_PROPERTY(ISNULL(sv, b), 'BaseType') FROM t", "money bit"),
        ("DECLARE @v sql_variant; SELECT @v = m FROM t; SELECT CAST(@v AS varchar(9)), SQL_VARIANT_PROPERTY(@v, 'BaseType')", "1.50 money"),
        ("DECLARE @v sql_variant; SELECT @v = c FROM t; SELECT SQL_VARIANT_PROPERTY(@v, 'BaseType')", "char"),
        ("DECLARE @s varchar(50) = ''; SELECT @s = CONCAT(@s, m, '|') FROM t; SELECT @s", "1.50|"),
        ("SELECT SQL_VARIANT_PROPERTY(dbo.f(), 'BaseType')", "money"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn blanks_of_a_name_belong_to_the_name() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t (id int, b text); INSERT t VALUES (1, 'abc')");
    for (sql, expected) in [
        ("SELECT IIF(OBJECT_ID('t ') IS NULL, 0, 1), IIF(OBJECT_ID(' t') IS NULL, 0, 1), IIF(OBJECT_ID('[t] ') IS NULL, 0, 1), IIF(OBJECT_ID('dbo .t') IS NULL, 0, 1)", "1 0 0 1"),
        ("SELECT '<' + PARSENAME('a . b', 1) + '>', PARSENAME('[a] .b', 1), PARSENAME('a.', 2), PARSENAME('[].a', 1)", "< b> NULL NULL a"),
        ("SELECT 0., 1., 0.+1, 0. * 2", "0.0 1 1.0 0.0"),
        ("SELECT DATALENGTH(b) FROM t", "3"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_column_keeps_its_alias_type() {
    let mut s = session();
    for sql in [
        "CREATE TYPE ty FROM varchar(9) NOT NULL",
        "CREATE TABLE u (a ty, b sysname, c int, d AS c + 1, e AS a, f AS ISNULL(c, 0), g ty NULL)",
        "CREATE VIEW v AS SELECT a, b, a + 'x' x FROM u",
        "SELECT * INTO w FROM u",
        "CREATE FUNCTION f(@a ty) RETURNS @t TABLE (x ty, y sysname) AS BEGIN INSERT @t VALUES (@a, 'q') RETURN END",
    ] {
        assert_eq!(run(&mut s, sql), "", "{sql}");
    }
    let types = |table: &str| format!(
        "SELECT TYPE_NAME(user_type_id), is_nullable FROM sys.columns WHERE object_id = OBJECT_ID('{table}') ORDER BY column_id");
    for (sql, expected) in [
        (types("u"), "ty 0;sysname 0;int 1;int 1;ty 0;int 0;ty 1"),
        (types("v"), "ty 0;sysname 0;varchar 0"),
        (types("w"), "ty 0;sysname 0;int 1;int 1;ty 0;int 0;ty 1"),
        (types("f"), "ty 0;sysname 0"),
        ("SELECT * FROM f('z')".into(), "z q"),
        ("SELECT usertype FROM syscolumns WHERE id = OBJECT_ID('u') AND name IN ('b', 'c') ORDER BY colid".into(), "18;7"),
        ("SELECT user_type_name, user_type_schema FROM sys.dm_exec_describe_first_result_set('SELECT a, b, c FROM u', NULL, 0)".into(),
            "ty dbo;sysname sys;NULL NULL"),
        ("SELECT COLUMN_NAME, DOMAIN_NAME FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_NAME = 'u' AND DOMAIN_NAME IS NOT NULL ORDER BY 1".into(),
            "a ty;e ty;g ty"),
        ("DROP TYPE ty".into(), "E3732.1"),
        ("CREATE TABLE #t (a ty)".into(), "E2715.6"),
        ("CREATE TABLE x (a nope.sysname)".into(), "E2715.6"),
        ("DROP VIEW v; DROP FUNCTION f; DROP TABLE u, w; DROP TYPE ty".into(), ""),
    ] {
        assert_eq!(run(&mut s, &sql), expected, "{sql}");
    }
}

#[test]
fn a_parameter_of_an_alias_type_has_the_base_type_in_the_result() {
    let mut s = session();
    run(&mut s, "CREATE TYPE ti FROM int");
    run(&mut s, "CREATE FUNCTION f(@a ti) RETURNS TABLE AS RETURN SELECT @a b");
    assert_eq!(run(&mut s, "SELECT TYPE_NAME(system_type_id), max_length FROM sys.columns WHERE object_id = OBJECT_ID('f')"), "int 4");
}

#[test]
fn a_datetimeoffset_takes_two_styles() {
    let mut s = session();
    let value = "CAST('2024-01-02 03:04:05 +02:00' AS datetimeoffset)";
    for (sql, expected) in [
        (format!("SELECT CONVERT(varchar(30), CONVERT(datetime2(0), {value}, 0), 120), CONVERT(varchar(30), CONVERT(datetime2(0), {value}, 1), 120)"),
            "2024-01-02 03:04:05 2024-01-02 01:04:05"),
        (format!("SELECT CONVERT(datetime, {value}, 120)"), "E9809.1"),
        (format!("SELECT TRY_CONVERT(date, {value}, 3)"), "NULL"),
        ("SELECT CONVERT(datetimeoffset, '2024-01-02 03:04:05.123 +02:00', 109)".into(), "E9807.0"),
        ("SELECT CONVERT(datetimeoffset, '2024-01-02 03:04:05.123 +02:00', 101)".into(), "E241.1"),
    ] {
        assert_eq!(run(&mut s, &sql), expected, "{sql}");
    }
}

#[test]
fn the_last_parseonly_decides_for_the_batch() {
    let mut s = session();
    for (sql, expected) in [
        ("SET PARSEONLY ON SELECT 1 SET PARSEONLY OFF SELECT 2", "1;2"),
        ("SELECT 1 IF 1 = 0 SET PARSEONLY ON SELECT 3", ""),
        ("SELECT nope FROM nope", ""),
        ("SET PARSEONLY OFF SELECT 8", "8"),
        ("EXEC('SET PARSEONLY ON SELECT 1') SELECT 9", "9"),
        ("SELECT 10", "10"),
        ("CREATE PROC p AS SET PARSEONLY ON SELECT 1", "E1059.1"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_float_text_that_is_too_small_is_zero() {
    let mut s = session();
    assert_eq!(run(&mut s, "SELECT IIF(4.9E-324 = 0, 1, 0), IIF(CAST('1E-310' AS float) = 0, 1, 0), IIF(1E-300 / 1E10 > 0, 1, 0)"), "1 1 1");
}

#[test]
fn hashbytes_has_md4() {
    let mut s = session();
    // The test values of RFC 1320.
    for (text, digest) in [
        ("", "31D6CFE0D16AE931B73C59D7E0C089C0"),
        ("abc", "A448017AAF21D8525FC10AE87AA6729D"),
        ("12345678901234567890123456789012345678901234567890123456789012345678901234567890", "E33B4DDC9C38F2199C3E7B164FCC0536"),
    ] {
        assert_eq!(run(&mut s, &format!("SELECT CONVERT(varchar(40), HASHBYTES('md4', '{text}'), 2)")), digest);
    }
    assert_eq!(run(&mut s, "SELECT HASHBYTES('md2', 'abc')"), "NULL");
}

#[test]
fn an_aggregate_of_a_parameter_belongs_to_the_function() {
    let mut s = session();
    for sql in [
        "CREATE TABLE b(id int, aid int, x int) INSERT b VALUES(1,1,3),(2,1,1),(3,3,2)",
        "CREATE TABLE c(id int, x int, s varchar(5)) INSERT c VALUES(1,1,'x'),(2,3,'Y'),(3,NULL,NULL)",
        "CREATE FUNCTION h1(@p int) RETURNS TABLE AS RETURN SELECT MAX(@p) m, COUNT(@p) n, SUM(@p*2) s FROM b",
        "CREATE FUNCTION h2(@p int) RETURNS TABLE AS RETURN SELECT MAX(@p) m, COUNT(@p) n",
        "CREATE FUNCTION h3(@p varchar(5)) RETURNS TABLE AS RETURN SELECT STRING_AGG(@p,',') m, COUNT(DISTINCT @p) d FROM b",
        "CREATE FUNCTION h4(@p int) RETURNS TABLE AS RETURN SELECT aid, SUM(x+@p) m FROM b GROUP BY aid HAVING MAX(@p)>0",
    ] {
        run(&mut s, sql);
    }
    for (sql, expected) in [
        ("SELECT q.id, z.* FROM c q CROSS APPLY h1(q.x) z ORDER BY 1", "1 1 3 6;2 3 3 18;3 NULL 0 NULL"),
        ("SELECT q.id, z.* FROM c q CROSS APPLY h2(q.x) z ORDER BY 1", "1 1 1;2 3 1;3 NULL 0"),
        ("SELECT q.id, z.* FROM c q CROSS APPLY h3(q.s) z ORDER BY 1", "1 x,x,x 1;2 Y,Y,Y 1;3 NULL 0"),
        ("SELECT q.id, z.* FROM c q OUTER APPLY h4(q.x) z ORDER BY 1, 2", "1 1 6;1 3 3;2 1 10;2 3 5;3 NULL NULL"),
        // Every row of the caller stays.
        ("SELECT q.id, (SELECT m FROM h2(q.x)) FROM c q ORDER BY 1", "1 1;2 3;3 NULL"),
        ("SELECT * FROM h2(NULL)", "NULL 0"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn an_aggregate_of_outer_columns_is_checked() {
    let mut s = session();
    run(&mut s, "CREATE TABLE b(id int, x int, s varchar(5)) INSERT b VALUES(1,3,'a'),(2,1,'B')");
    run(&mut s, "CREATE TABLE c(id int, x int) INSERT c VALUES(1,1),(2,3)");
    for (sql, expected) in [
        ("SELECT (SELECT MAX(q.x+b.x) FROM b) FROM c q", "E8124.1"),
        ("SELECT id FROM c q WHERE x<(SELECT SUM(CASE WHEN b.id=q.id THEN 1 ELSE 0 END) FROM b)", "E8124.1"),
        ("UPDATE c SET x=(SELECT SUM(b.x+c.x) FROM b)", "E8124.1"),
        ("SELECT z.m FROM c q CROSS APPLY (SELECT MAX(q.x) m FROM b) z", "E4101.1"),
        ("SELECT z.m FROM c q CROSS APPLY (SELECT (SELECT MAX(q.x)) m FROM b) z", "E4101.1"),
        ("SELECT id FROM c q WHERE x<(SELECT SUM(q.x) FROM b)", "E147.1"),
        ("SELECT q.id FROM c q JOIN b ON b.id=(SELECT MAX(q.x) FROM b b2)", "E1015.1"),
        ("UPDATE c SET x=(SELECT SUM(c.x) FROM b)", "E157.1"),
        ("SELECT q.id, (SELECT MAX(q.x+q.id) FROM b WHERE b.id=1) FROM c q GROUP BY q.id ORDER BY 1", "1 2;2 5"),
        ("SELECT q.id, (SELECT SUM(b.x+q.id) OVER() FROM b WHERE id=1) FROM c q ORDER BY 1", "1 4;2 5"),
        ("SELECT STRING_AGG(s, s) FROM b", "E8733.1"),
        ("SELECT STRING_AGG(s, CAST(',' AS varchar(3))) FROM b", "E8733.1"),
        ("SELECT STRING_AGG(s, '+'+';') FROM b", "a+;B"),
        ("DECLARE @v varchar(3)=';' SELECT STRING_AGG(s, @v) FROM b", "a;B"),
    ] {
        assert_eq!(run(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn a_source_can_have_the_alias_of_the_table_that_its_argument_names() {
    let mut s = session();
    for sql in [
        "CREATE TABLE a(id int PRIMARY KEY, x int, value varchar(20)) INSERT a VALUES(1,2,'p,q'),(2,1,'q'),(3,NULL,'r,s,t')",
        "CREATE FUNCTION m1(@p int) RETURNS @r TABLE(id int, x int) AS BEGIN INSERT @r SELECT id, x FROM a WHERE id<=@p RETURN END",
        "CREATE FUNCTION i1(@p int) RETURNS TABLE AS RETURN SELECT id, x FROM a WHERE id<=@p",
    ] {
        run(&mut s, sql);
    }
    for (from, expected) in [
        ("m1(t.id) t", "1 1;2 2;3 3"),
        ("i1(t.id) t", "1 1;2 2;3 3"),
        ("a b CROSS APPLY (SELECT t.id v WHERE t.id>1) t", "1 0;2 3;3 3"),
        ("a b CROSS APPLY m1(t.id+b.id-1) t", "1 6;2 8;3 9"),
        ("a b CROSS APPLY i1(t.id) t", "1 3;2 6;3 9"),
        ("STRING_SPLIT(t.value,',') t", "1 2;2 1;3 3"),
    ] {
        let sql = format!("SELECT t.id, z.n FROM a t CROSS APPLY (SELECT COUNT(*) n FROM {from}) z ORDER BY 1");
        assert_eq!(run(&mut s, &sql), expected, "{sql}");
    }
    let nested = "SELECT t.id FROM a t WHERE EXISTS(SELECT 1 FROM m1(t.id) t CROSS APPLY \
        (SELECT COUNT(*) c FROM m1(t.id) t WHERE t.id>1) q WHERE q.c>0) ORDER BY 1";
    assert_eq!(run(&mut s, nested), "2;3");
}

#[test]
fn a_failed_trigger_has_used_identity_values() {
    for (sql, log, own) in [
        ("UPDATE p SET x=9", "3", "1"),
        ("BEGIN TRY UPDATE p SET x=9 END TRY BEGIN CATCH IF @@TRANCOUNT>0 ROLLBACK END CATCH", "3", "1"),
        ("INSERT k(q) VALUES(9)", "2", "2"),
        ("INSERT k(q) VALUES(1),(2),(9)", "2", "4"),
        // The trigger inserts a row that CHECK refuses.
        ("INSERT k(q) VALUES(8)", "2", "3"),
        ("INSERT k(q) VALUES(1),(77)", "1", "3"),
    ] {
        let mut s = session();
        for setup in [
            "CREATE TABLE lg(n int IDENTITY PRIMARY KEY, w varchar(20))",
            "CREATE TABLE p(id int PRIMARY KEY, x int) INSERT p VALUES(1,1),(2,2)",
            "CREATE TABLE k(id int IDENTITY PRIMARY KEY, q int CHECK(q<50))",
            "CREATE TRIGGER tp ON p AFTER UPDATE AS BEGIN INSERT lg(w) SELECT 't' FROM inserted; THROW 50001,'no',1 END",
            "CREATE TRIGGER tk ON k AFTER INSERT AS BEGIN IF TRIGGER_NESTLEVEL()>1 RETURN
                IF EXISTS(SELECT 1 FROM inserted WHERE q IN(8,9)) INSERT lg(w) VALUES('k')
                IF EXISTS(SELECT 1 FROM inserted WHERE q=8) INSERT k(q) VALUES(99)
                IF EXISTS(SELECT 1 FROM inserted WHERE q=9) THROW 50002,'no',1 END",
        ] {
            run(&mut s, setup);
        }
        run(&mut s, sql);
        assert_eq!(run(&mut s, "INSERT lg(w) VALUES('end') SELECT MAX(n) FROM lg"), log, "{sql}");
        assert_eq!(run(&mut s, "INSERT k(q) VALUES(10) SELECT MAX(id) FROM k"), own, "{sql}");
    }
}

#[test]
fn the_error_of_a_failed_trigger_lasts_for_one_statement() {
    let mut s = session();
    for sql in [
        "CREATE TABLE p(id int PRIMARY KEY, x int) INSERT p VALUES(1,1)",
        "CREATE TRIGGER t0 ON p AFTER UPDATE AS BEGIN IF EXISTS(SELECT 1 FROM inserted WHERE x=4) THROW 50001,'t',1; \
            IF EXISTS(SELECT 1 FROM inserted WHERE x=6) BEGIN RAISERROR('no',16,1) ROLLBACK END END",
    ] {
        run(&mut s, sql);
    }
    for (value, number) in [(4, 50001), (6, 50000)] {
        let sql = format!("BEGIN TRY UPDATE p SET x={value} END TRY BEGIN CATCH SELECT @@ERROR SELECT @@ERROR END CATCH SELECT @@ERROR");
        assert_eq!(run(&mut s, &sql).split([';', '|', '/', '\n']).map(str::trim).filter(|v| !v.is_empty()).collect::<Vec<_>>(),
            [number.to_string().as_str(), "0", "0"], "{sql}");
    }
}

#[test]
fn a_failed_statement_in_try_reports_no_rows() {
    let mut s = session();
    run(&mut s, "CREATE TABLE p(id int PRIMARY KEY, s varchar(9)) INSERT p VALUES(1,'1'),(2,'x')");
    let counts = |s: &mut Session, sql: &str| -> Vec<u64> {
        s.execute_batch(sql).unwrap().iter().filter_map(|o| match o {
            ExecOutput::RowCount { count, .. } => Some(*count),
            _ => None,
        }).collect()
    };
    for select in ["SELECT CAST('a' AS int)", "SELECT 1/0", "SELECT CAST(s AS int) FROM p ORDER BY id"] {
        let sql = format!("BEGIN TRY {select} END TRY BEGIN CATCH DECLARE @i int END CATCH");
        assert_eq!(counts(&mut s, &sql), [0], "{sql}");
        assert_eq!(counts(&mut s, &format!("SET NOCOUNT ON {sql} SET NOCOUNT OFF")), [0u64; 0], "{sql}");
    }
}

#[test]
fn a_bad_row_comes_before_a_missing_row_of_the_same_table() {
    let mut s = session();
    run(&mut s, "CREATE TABLE p(id int PRIMARY KEY, x int CONSTRAINT ckp CHECK(x<100), r int CONSTRAINT fk REFERENCES p(id)) INSERT p VALUES(1,1,NULL)");
    run(&mut s, "CREATE TABLE s(n int IDENTITY PRIMARY KEY, id int, x int, r int) INSERT s(id,x,r) VALUES(7,1,77),(8,118,NULL)");
    let mut failure = |sql: &str| match s.execute_batch(sql) {
        Err(e) => e.message,
        Ok(out) => out.into_iter().find_map(|o| match o { ExecOutput::Error(e) => Some(e.message), _ => None }).unwrap_or_default(),
    };
    assert!(failure("INSERT p SELECT id,x,r FROM s ORDER BY n").contains("\"ckp\""));
    assert!(failure("INSERT p SELECT id,x,r FROM s WHERE x<100").contains("\"fk\""));
}

#[test]
fn a_select_calls_a_function_once_for_the_same_arguments() {
    let mut s = session();
    for sql in [
        "CREATE TABLE t(id int PRIMARY KEY, x int) INSERT t SELECT value, value%3 FROM GENERATE_SERIES(1,300)",
        "CREATE FUNCTION f(@p int) RETURNS int AS BEGIN DECLARE @i int=0, @s int=0 WHILE @i<2000 BEGIN SET @i+=1 SET @s+=@p END RETURN @s+(SELECT MAX(id) FROM t WHERE x=@p) END",
        "CREATE FUNCTION g(@p int) RETURNS @r TABLE(v int) AS BEGIN INSERT @r SELECT MAX(id) FROM t WHERE x=@p RETURN END",
    ] {
        run(&mut s, sql);
    }
    let sum = "SELECT SUM(dbo.f(x)) FROM t";
    assert_eq!(run(&mut s, sum), "689700");
    // A cached result does not outlive its statement.
    run(&mut s, "UPDATE t SET id=1000 WHERE id=300");
    assert_eq!(run(&mut s, sum), "759700");
    let rows = "SELECT DISTINCT t.x, g.v, dbo.f(t.x) FROM t CROSS APPLY g(t.x) g ORDER BY 1";
    assert_eq!(run(&mut s, rows), "0 1000 1000;1 298 2298;2 299 4299");
    assert_eq!(run(&mut s, &format!("DELETE t WHERE id=1000 {rows}")), "0 297 297;1 298 2298;2 299 4299");
    // Writes see their own rule, and nothing is kept for them.
    run(&mut s, "UPDATE t SET x=dbo.f(x) WHERE id<4");
    assert_eq!(run(&mut s, "SELECT x FROM t WHERE id<4 ORDER BY id"), "2298;4299;297");
}

#[test]
fn a_function_that_reads_a_random_number_runs_for_each_row() {
    let mut s = session();
    for sql in [
        "CREATE TABLE t(id int PRIMARY KEY) INSERT t SELECT value FROM GENERATE_SERIES(1,50)",
        "CREATE VIEW w AS SELECT NEWID() n",
        "CREATE FUNCTION r(@p int) RETURNS uniqueidentifier AS BEGIN DECLARE @n uniqueidentifier SELECT @n=n FROM w RETURN @n END",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(run(&mut s, "SELECT COUNT(DISTINCT dbo.r(1)) FROM t"), "50");
}

#[test]
fn an_error_of_a_value_rolls_back_the_transaction_like_a_conversion() {
    for (sql, number) in [
        ("MERGE p t USING (VALUES(1,5),(1,6)) s(id,q) ON t.id=s.id WHEN MATCHED THEN UPDATE SET x=s.q;", "E8672"),
        ("SELECT CAST(v AS money) FROM (VALUES('x')) t(v)", "E235"),
        ("SELECT JSON_VALUE(v,'strict $.b') FROM (VALUES('{\"a\":1}')) t(v)", "E13608"),
        ("SELECT STRING_ESCAPE('a',v) FROM (VALUES('x')) t(v)", "E13622"),
        ("SELECT CAST(v AS xml) FROM (VALUES('<a>')) t(v)", "E9400"),
    ] {
        let mut s = session();
        run(&mut s, "CREATE TABLE p(id int PRIMARY KEY, x int) INSERT p VALUES(1,1) CREATE TABLE lg(w varchar(9))");
        run(&mut s, &format!("CREATE PROC sp AS {sql}"));
        assert!(run(&mut s, &format!("BEGIN TRAN INSERT lg VALUES('a') {sql} INSERT lg VALUES('b')")).contains(number), "{sql}");
        assert_eq!(run(&mut s, "SELECT @@TRANCOUNT, COUNT(*) FROM lg"), "0 0", "{sql}");
        assert!(run(&mut s, "EXEC sp INSERT lg VALUES('c')").contains(number), "{sql}");
        assert_eq!(run(&mut s, "SELECT COUNT(*) FROM lg"), "0", "{sql}");
    }
}

#[test]
fn triggers_call_each_other_up_to_the_nesting_limit() {
    // As a thread of the server.
    pockettsql_types::stack::with_room(|| {
        let mut s = session();
        let log = |w: &str| format!("SET NOCOUNT ON INSERT lg VALUES('{w}', TRIGGER_NESTLEVEL())");
        run(&mut s, "CREATE TABLE a(id int PRIMARY KEY, x int, s varchar(9)) INSERT a VALUES(1,0,'a') CREATE TABLE b(id int, x int) INSERT b VALUES(1,0)");
        run(&mut s, "CREATE TABLE lg(n int IDENTITY, w varchar(9), t int)");
        let again = "IF (SELECT MAX(x) FROM a)<4 UPDATE a SET x=x+1";
        run(&mut s, &format!("CREATE TRIGGER t0 ON a AFTER UPDATE AS {} {again}", log("t0")));
        run(&mut s, "UPDATE a SET x=1");
        assert_eq!(run(&mut s, "SELECT x FROM a SELECT w, t FROM lg ORDER BY n"), "2;t0 1", "a trigger does not call itself");
        run(&mut s, &format!("CREATE TRIGGER t1 ON a AFTER UPDATE AS {} {again}", log("t1")));
        run(&mut s, "DELETE lg UPDATE a SET x=1");
        assert_eq!(run(&mut s, "SELECT x FROM a SELECT w, t FROM lg ORDER BY n"), "4;t0 1;t1 2;t0 3;t1 4;t1 1");
        run(&mut s, "ALTER TRIGGER t0 ON a AFTER UPDATE AS UPDATE a SET s='t0'");
        run(&mut s, "ALTER TRIGGER t1 ON a AFTER UPDATE AS UPDATE a SET s='t1'");
        assert!(run(&mut s, "UPDATE a SET x=9").contains("E217.1"));
        assert_eq!(run(&mut s, "SELECT x, s, @@TRANCOUNT FROM a"), "4 a 0");
        // INSTEAD OF: an AFTER trigger of the same table writes the table itself.
        run(&mut s, "DROP TRIGGER t0, t1 DELETE lg");
        run(&mut s, &format!("CREATE TRIGGER t0 ON a INSTEAD OF UPDATE AS {} UPDATE a SET x=1 UPDATE b SET x=x+1", log("i")));
        run(&mut s, &format!("CREATE TRIGGER t1 ON a AFTER UPDATE AS {} {again}", log("f")));
        run(&mut s, "UPDATE a SET x=7");
        assert_eq!(run(&mut s, "SELECT x FROM a SELECT w, t FROM lg ORDER BY n"), "2;i 1;f 2");
        run(&mut s, "CREATE TRIGGER t2 ON b AFTER UPDATE AS UPDATE a SET x=x+10");
        assert!(run(&mut s, "UPDATE a SET x=7").contains("E570.1"));
    });
}

#[test]
fn an_apply_does_not_compute_a_column_that_nothing_reads() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t(id int PRIMARY KEY, x int, s varchar(9)) INSERT t VALUES(1,1,'7'),(2,0,'b'),(3,2,NULL)");
    run(&mut s, "CREATE TABLE d(id int, n int) INSERT d VALUES(1,0),(2,0)");
    run(&mut s, "CREATE FUNCTION f(@p int) RETURNS TABLE AS RETURN SELECT id, 10/x v, CAST(s AS int) c FROM t WHERE id>=@p");
    for from in ["f(t.id)", "(SELECT t.id, 10/t.x v)", "(SELECT TOP 5 u.id, 10/u.x v FROM t u WHERE u.id=t.id ORDER BY u.id)",
        "(SELECT u.id, SUM(10/u.x) v FROM t u WHERE u.id=t.id GROUP BY u.id)", "(SELECT id, 10/x v FROM t u UNION ALL SELECT t.id, 1/t.x)"] {
        assert_eq!(run(&mut s, &format!("SELECT COUNT(q.id) FROM t CROSS APPLY {from} q WHERE q.id=1")), "1".replace('1', if from.contains("UNION") { "4" } else { "1" }), "{from}");
        assert!(run(&mut s, &format!("SELECT q.v FROM t CROSS APPLY {from} q")).contains("E8134"), "{from}");
    }
    assert_eq!(run(&mut s, "SELECT q.id FROM t CROSS APPLY (VALUES(t.id, 1/t.x)) q(id, v) ORDER BY 1"), "1;2;3");
    // A column that orders the rows is read, and an aggregate gives one row.
    assert_eq!(run(&mut s, "SELECT DISTINCT q.id FROM t CROSS APPLY (SELECT TOP 1 u.id, -u.x v FROM t u ORDER BY v) q"), "3");
    assert_eq!(run(&mut s, "SELECT t.id FROM t CROSS APPLY (SELECT MAX(u.x) m, 1 o FROM t u WHERE u.id>t.id) q ORDER BY 1"), "1;2;3");
    run(&mut s, "UPDATE d SET n=q.id FROM d CROSS APPLY f(d.id) q WHERE q.id=d.id");
    assert_eq!(run(&mut s, "SELECT * FROM d ORDER BY 1"), "1 1;2 2");
    // The star of EXISTS is not a list of columns.
    assert_eq!(run(&mut s, "SELECT 1 WHERE EXISTS(SELECT *)"), "1");
    assert_eq!(run(&mut s, "SELECT 1 WHERE EXISTS(SELECT * FROM t CROSS APPLY f(t.id) q)"), "1");
}

#[test]
fn a_missing_object_in_a_function_matters_only_when_the_function_runs() {
    let mut s = session();
    for sql in [
        "CREATE TABLE t(x int) INSERT t VALUES(1),(2)",
        "CREATE FUNCTION s(@p int) RETURNS int AS BEGIN RETURN (SELECT MAX(x) FROM nope WHERE x<@p) END",
        "CREATE FUNCTION s_ni(@p int) RETURNS int AS BEGIN DECLARE @r int WHILE 1=0 BREAK SELECT @r=MAX(x) FROM nope WHERE x<@p RETURN @r END",
        "CREATE VIEW v AS SELECT dbo.s(x) a, x FROM t",
        "CREATE FUNCTION i(@p int) RETURNS TABLE AS RETURN SELECT dbo.s(x) a, x FROM t WHERE x>@p",
    ] {
        assert_eq!(run(&mut s, sql), "", "{sql}");
    }
    assert_eq!(run(&mut s, "SELECT COUNT(*) FROM v"), "2");
    // SQL Server 2022 Froid pre-pass emits 208 for inlineable `s`, then evaluates CASE -> 5;5.
    assert_eq!(run(&mut s, "SELECT CASE WHEN x=99 THEN dbo.s(x) ELSE 5 END FROM t"), "E208.1;5;5");
    assert_eq!(run(&mut s, "SELECT dbo.s(1)"), "E208.1;E208.1");
    // Non-inlineable `s_ni` (contains WHILE) skips Froid pre-pass.
    assert_eq!(run(&mut s, "SELECT CASE WHEN x=99 THEN dbo.s_ni(x) ELSE 5 END FROM t"), "5;5");
    assert_eq!(run(&mut s, "SELECT dbo.s_ni(1)"), "E208.1");
    for sql in ["SELECT a FROM v", "SELECT a FROM i(0)"] {
        assert_eq!(run(&mut s, sql), "E208.1", "{sql}");
    }
    run(&mut s, "CREATE TABLE nope(x int) INSERT nope VALUES(0)");
    assert_eq!(run(&mut s, "SELECT dbo.s(1)"), "0");
    assert_eq!(run(&mut s, "SELECT a FROM v"), "0;0");
}

#[test]
fn a_node_has_the_bytes_and_the_errors_of_the_server() {
    let mut s = session();
    assert_eq!(run(&mut s, "SELECT CAST('/1/2.5/' AS hierarchyid), CAST(CAST('/-1/' AS hierarchyid) AS varbinary(9)), CAST(0x5AC0 AS hierarchyid).ToString()"),
        "0x5BA3 0x3F80 /1/1/");
    for text in ["", "1", "/1", "//", "/a/", "/01/", "/-0/", "/+1/", "/1./"] {
        assert_eq!(run(&mut s, &format!("SELECT CAST('{text}' AS hierarchyid) SELECT 1")), "E6522.2;1", "{text}");
    }
    run(&mut s, "CREATE TABLE t(h hierarchyid PRIMARY KEY, l AS h.GetLevel(), n int) INSERT t VALUES('/1/',1),('/',0),('/1/1/',2),('/2/',3)");
    assert_eq!(run(&mut s, "BEGIN TRAN INSERT t VALUES('/x/',9) SELECT @@TRANCOUNT, COUNT(*) FROM t ROLLBACK"), "E6522.1;1 4");
    assert_eq!(run(&mut s, "SELECT n, l FROM t ORDER BY h"), "0 0;1 1;2 2;3 1");
    assert_eq!(run(&mut s, "SELECT h.GetLevel(), COUNT(*) FROM t GROUP BY h.GetLevel() ORDER BY 1"), "0 1;1 2;2 1");
    assert_eq!(run(&mut s, "SELECT n FROM t WHERE h = '/1/' AND h > 0x"), "1");
    // Only a last byte of zero is refused at once.
    assert_eq!(run(&mut s, "SELECT CAST(0x5800 AS hierarchyid)"), "E6522.2");
    assert_eq!(run(&mut s, "INSERT t VALUES(0xFFFF, 4) SELECT MAX(h) FROM t"), "0xFFFF");
    assert_eq!(run(&mut s, "SELECT MAX(h).ToString() FROM t"), "E6522.2");
    for (sql, error) in [
        ("SELECT h.getlevel() FROM t", "E6506.10"), ("SELECT h.GetLevel FROM t", "E6592.3"), ("SELECT h.GetAncestor() FROM t", "E174.1"),
        ("SELECT dbo.t.h.GetLevel() FROM t", "E344.1"), ("SELECT n.GetLevel() FROM t", "E4121.1"), ("SELECT LEN(h) FROM t", "E8116.1"),
        ("SELECT CONCAT(h, 'a') FROM t", "E257.3"), ("SELECT hierarchyid::Null", "E156.1"), ("SELECT CAST(1 AS hierarchyid)", "E529.1"),
    ] {
        assert_eq!(run(&mut s, sql), error, "{sql}");
    }
    run(&mut s, "DELETE t WHERE n=4");
    assert_eq!(run(&mut s, "SELECT h FROM t WHERE n=1 FOR JSON PATH SELECT h FROM t WHERE n=1 FOR XML PATH"), r#"[{"h":"\/1\/"}];<row><h>/1/</h></row>"#);
}

#[test]
fn geometry_and_geography_have_the_bytes_and_the_errors_of_the_server() {
    let mut s = session();
    assert_eq!(run(&mut s, "SELECT CAST('POINT(1 2)' AS geometry), CAST('POINT(1 2)' AS geography), CAST('LINESTRING(0 0,1 1)' AS geometry)"),
        "0x00000000010C000000000000F03F0000000000000040 0xE6100000010C0000000000000040000000000000F03F \
         0x00000000011400000000000000000000000000000000000000000000F03F000000000000F03F");
    assert_eq!(run(&mut s, "SELECT geometry::Parse('point( 0.00001 1.50 null 7)').ToString() SELECT geometry::Parse('POINT(1 2 3 4)').STAsText()"),
        "POINT (1E-05 1.5 NULL 7);POINT (1 2)");
    for text in ["", " ", "x", "POINT(1,2)", "POINT(1 2", "POINT EMPTYx", "LINESTRING(1 1)", "POLYGON(())", "POLYGON((0 0,1 1,2 2))", "TRIANGLE((0 0,1 0,1 1,0 0))"] {
        for ty in ["geometry", "geography"] {
            assert_eq!(run(&mut s, &format!("SELECT CAST('{text}' AS {ty}) SELECT 1")), "E6522.1;1", "{ty} {text}");
            assert_eq!(run(&mut s, &format!("SELECT TRY_CAST('{text}' AS {ty})")), "NULL", "{ty} {text}");
        }
    }
    assert_eq!(run(&mut s, "SELECT CAST('POINT(1 91)' AS geography)"), "E6522.1");
    run(&mut s, "CREATE TABLE t(id int PRIMARY KEY, g geometry) INSERT t VALUES(1,'POINT(1 2)'),(2,NULL),(3,'LINESTRING(0 0,1 1)')");
    assert_eq!(run(&mut s, "BEGIN TRAN INSERT t VALUES(4,'POINT(1)') SELECT @@TRANCOUNT, COUNT(*) FROM t ROLLBACK"), "E6522.1;1 3");
    // An invalid figure is a value, and its measures are errors.
    assert_eq!(run(&mut s, "DECLARE @g geometry='POLYGON((0 0,1 1,0 1,1 0,0 0))' SELECT @g.STIsValid(), @g.STSrid, @g.IsValidDetailed()"),
        "0 0 24404: Not valid because polygon ring (1) intersects itself or some other ring.");
    assert_eq!(run(&mut s, "SELECT geometry::Parse('POLYGON((0 0,1 1,0 1,1 0,0 0))').STArea()"), "E6522.1");
    assert_eq!(run(&mut s, "DECLARE @g geometry='POLYGON((0 0,4 0,4 4,2 0,0 4,0 0))' SELECT @g.STIsValid()"), "0");
    for (sql, error) in [
        ("SELECT id FROM t ORDER BY g", "E249.1"), ("SELECT COUNT(*) FROM t GROUP BY g", "E249.1"), ("SELECT DISTINCT g FROM t", "E421.1"),
        ("SELECT g FROM t UNION SELECT g FROM t", "E5335.1"), ("SELECT id FROM t WHERE g='POINT(1 2)'", "E403.1"), ("CREATE INDEX i ON t(g)", "E1978.1"),
        ("CREATE STATISTICS i ON t(g)", "E1978.1"), ("SELECT COUNT(DISTINCT g) FROM t", "E8117.2"), ("SELECT g FROM t FOR XML AUTO", "E6865.1"),
        ("SELECT g FROM t FOR JSON AUTO", "E13604.1"), ("SELECT g.stx FROM t", "E6592.3"), ("SELECT g.STLength(1) FROM t", "E174.1"),
        ("SELECT g.Foo() FROM t", "E6506.10"), ("CREATE SPATIAL INDEX i ON t(id)", "E12002.1"),
    ] {
        assert_eq!(run(&mut s, sql), error, "{sql}");
    }
}

#[test]
fn spatial_methods_return_the_values_of_the_server() {
    let mut s = session();
    let two = "DECLARE @a geometry='POLYGON((0 0,4 0,4 4,0 4,0 0))', @b geometry='POLYGON((2 2,6 2,6 6,2 6,2 2))' ";
    assert_eq!(run(&mut s, &format!("{two}SELECT @a.STIntersects(@b), @a.STTouches(@b), @a.STOverlaps(@b), @a.STArea(), @a.STDistance('POINT(7 8)')")), "1 0 1 16 5");
    assert_eq!(run(&mut s, &format!("{two}SELECT @a.STUnion(@b).ToString()")), "POLYGON ((0 0, 4 0, 4 2, 6 2, 6 6, 2 6, 2 4, 0 4, 0 0))");
    // Areas that touch in a point stay apart, and an area takes in its points.
    assert_eq!(run(&mut s, "SELECT geometry::Parse('POLYGON((2 2,6 2,6 6,2 6,2 2))').STUnion('POLYGON((1 1,2 1,2 2,1 2,1 1))').ToString()"),
        "MULTIPOLYGON (((2 2, 6 2, 6 6, 2 6, 2 2)), ((1 1, 2 1, 2 2, 1 2, 1 1)))");
    assert_eq!(run(&mut s, "SELECT geometry::Parse('POINT(1 1)').STUnion('POLYGON((0 0,4 0,4 4,0 4,0 0))').ToString()"), "POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))");
    assert_eq!(run(&mut s, "SELECT geography::Parse('POINT(1 1)').STUnion('POLYGON((2 2,6 2,6 6,2 6,2 2))').ToString()"),
        "GEOMETRYCOLLECTION (POINT (1 1), POLYGON ((2 6, 2 2, 6 2, 6 6, 2 6)))");
    assert_eq!(run(&mut s, "SELECT geometry::Parse('LINESTRING(0 0,4 4)').STCrosses('MULTIPOINT((1 1),(9 9))')"), "0");
    assert_eq!(run(&mut s, "SELECT geometry::Parse('CIRCULARSTRING(0 0,1 1,2 0)').STConvexHull().ToString()"),
        "CURVEPOLYGON (COMPOUNDCURVE (CIRCULARSTRING (2 0, 1 1, 0 0), (0 0, 2 0)))");
    // The server gives 156899.5679650511 meters.
    assert_eq!(run(&mut s, "SELECT ROUND(geography::Parse('LINESTRING(0 0,1 1)').STLength(), 2)"), "156899.57");
    assert_eq!(run(&mut s, "SELECT authority_name, unit_of_measure FROM sys.spatial_reference_systems WHERE spatial_reference_id=4326 SELECT COUNT(*) FROM sys.spatial_reference_systems"), "EPSG metre;393");
}

#[test]
fn set_changes_the_reference_system_of_a_spatial_value() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t(id int PRIMARY KEY, g geometry) INSERT t VALUES(1,'POINT(1 2)'),(2,NULL),(3,'POINT(3 3)')");
    assert_eq!(run(&mut s, "DECLARE @g geometry='POINT(1 2)' SET @g.STSrid='4322' SET @g.STSrid+=1 SELECT @g.STSrid, @g.ToString()"), "4323 POINT (1 2)");
    assert_eq!(run(&mut s, "UPDATE t SET g.STSrid=4326 WHERE id<>2 SELECT id, g.STSrid FROM t ORDER BY id"), "1 4326;2 NULL;3 4326");
    assert_eq!(run(&mut s, "UPDATE x SET g.STSrid=id FROM t x WHERE id=1 SELECT g.STSrid FROM t WHERE id=1"), "1");
    for (sql, error) in [
        ("UPDATE t SET g.STSrid=1", "E5302.1"), ("UPDATE t SET g.STSrid=NULL WHERE id=1", "E6522.1"), ("UPDATE t SET g.STX=1", "E6595.1"),
        ("UPDATE t SET g.stsrid=1", "E6592.3"), ("UPDATE t SET id.STSrid=1", "E4104.1"), ("UPDATE t SET g.STSrid=1, g=NULL", "E264.1"),
        ("DECLARE @g geometry SET @g.STSrid=1", "E5302.1"), ("DECLARE @i int SET @i.STSrid=1", "E258.1"),
        ("DECLARE @g geometry='POINT(1 2)' SET @g.ToString()", "E6201.1"),
    ] {
        assert_eq!(run(&mut s, sql), error, "{sql}");
    }
    assert_eq!(run(&mut s, "DECLARE @g geometry='POINT(1 2)' SET @g.STSrid=-5 SELECT @g.STSrid"), "E6522.1;0");
}

#[test]
fn a_write_does_not_compute_a_column_that_nothing_reads() {
    let mut s = session();
    run(&mut s, "CREATE TABLE q(i int, d AS 10/i)");
    assert_eq!(run(&mut s, "INSERT q VALUES(0),(5) UPDATE q SET i=0 WHERE i=0 SELECT i FROM q ORDER BY i"), "0;5");
    assert!(run(&mut s, "SELECT d FROM q").contains("E8134"));
    assert_eq!(run(&mut s, "INSERT q(i) OUTPUT inserted.i VALUES(0)"), "0");
    assert!(run(&mut s, "INSERT q(i) OUTPUT inserted.d VALUES(0)").contains("E8134"));
    assert_eq!(run(&mut s, "MERGE q USING(SELECT 7 z)s ON q.i=s.z WHEN NOT MATCHED THEN INSERT(i) VALUES(0) OUTPUT inserted.i;"), "0");
    run(&mut s, "CREATE TRIGGER tq ON q AFTER INSERT, UPDATE, DELETE AS SELECT COUNT(*) FROM inserted");
    assert_eq!(run(&mut s, "INSERT q VALUES(0) UPDATE q SET i=0 WHERE i=0 DELETE q WHERE i=0 SELECT COUNT(*) FROM q"), "1;4;0;1");
    run(&mut s, "DROP TRIGGER tq");
    // An index, a stored column and a check need the value.
    run(&mut s, "CREATE INDEX qd ON q(d)");
    assert_eq!(run(&mut s, "INSERT q VALUES(0)"), "E8134.1");
    assert_eq!(run(&mut s, "INSERT q VALUES(2) SELECT i FROM q WHERE d=5"), "2");
    run(&mut s, "DROP INDEX qd ON q");
    assert_eq!(run(&mut s, "INSERT q VALUES(0) SELECT COUNT(*) FROM q"), "3");
    assert_eq!(run(&mut s, "CREATE INDEX qd ON q(d)"), "E8134.1");
    assert_eq!(run(&mut s, "ALTER TABLE q ADD CHECK(d>0)"), "E1764.1");
    assert_eq!(run(&mut s, "ALTER TABLE q ADD e AS 1/i PERSISTED"), "E8134.1");
}

#[test]
fn json_constructors_escape_the_slash() {
    let mut s = session();
    assert_eq!(run(&mut s, "SELECT JSON_OBJECT('a/b':'x/y'), JSON_ARRAY('x/y')"), r#"{"a\/b":"x\/y"} ["x\/y"]"#);
}

/// The unexpected character of a JSON text and its position.
fn unexpected(s: &mut Session, sql: &str) -> String {
    let message = match s.execute_batch(sql) {
        Err(e) => e.message.to_string(),
        Ok(out) => out.into_iter().find_map(|o| if let ExecOutput::Error(e) = o { Some(e.message.to_string()) } else { None }).unwrap_or_default(),
    };
    message.split_once("Unexpected character ").map_or(message.clone(), |(_, rest)| rest.trim_end_matches('.').replace(" is found at position", ""))
}

#[test]
fn json_errors_name_the_character_where_the_reader_stops() {
    let mut s = session();
    for (sql, found) in [
        (r#"SELECT JSON_QUERY(N'.5','$.n')"#, "'.' 0"),
        (r#"SELECT JSON_VALUE(N'{"a":"\x"}','$.A')"#, "'\"' 5"),
        (r#"SELECT JSON_VALUE(N'{"a":1,}','$..a')"#, "'.' 2"),
        (r#"SELECT JSON_VALUE(N'[','$.b')"#, "'.' 1"),
        (r#"SELECT JSON_MODIFY(N'{"a"}','$.a',5)"#, "'}' 4"),
        (r#"SELECT JSON_VALUE(N'{"b":[1,,2],"a":1}','$.a')"#, "',' 8"),
        (r#"SELECT JSON_VALUE(N'{"a":1]','$.a.b')"#, "']' 6"),
        (r#"SELECT JSON_MODIFY(N'{"a":"x"y}','strict $.c',0)"#, "'y' 8"),
        (r#"SELECT JSON_QUERY(N'[1,[2,3],{"a":[]}]','$[last]')"#, "'l' 2"),
        (r#"SELECT * FROM OPENJSON(N'{"a":1/*c*/}')"#, "'1' 5"),
    ] {
        assert_eq!(unexpected(&mut s, sql), found, "{sql}");
    }
    // The reader stops at the value, so what follows is not checked.
    for (sql, rows) in [
        (r#"SELECT JSON_VALUE(N'{"a":1 "b":2}','$.a')"#, "1"),
        (r#"SELECT JSON_QUERY(N'{"a":1]','$.a')"#, "NULL"),
        (r#"SELECT * FROM OPENJSON(N'{"a":[1,2]x','$.a')"#, "0 1 2;1 2 2"),
        (r#"SELECT JSON_PATH_EXISTS(N'{"a" 1}','$.A')"#, "0"),
        (r#"SELECT JSON_MODIFY(N'{"a"x}','$[0][0][0]',0)"#, r#"{"a"x}"#),
    ] {
        assert_eq!(run(&mut s, sql), rows, "{sql}");
    }
}

#[test]
fn a_constant_json_text_is_checked_before_the_batch_runs() {
    let mut s = session();
    assert_eq!(run(&mut s, "IF 1=0 SELECT JSON_QUERY(N'x'+N'y','$.a') ELSE SELECT 5"), "E13609.1");
    assert_eq!(run(&mut s, "SELECT 1 SELECT JSON_VALUE((SELECT 'x'),'$.a')"), "E13609.1");
    assert_eq!(run(&mut s, "DECLARE @j nvarchar(9)='x' IF 1=0 SELECT JSON_VALUE(@j,'$.a') ELSE SELECT 5"), "5");
    assert_eq!(run(&mut s, "DECLARE @n nvarchar(9) BEGIN TRY SELECT JSON_VALUE('{\"a\":1}',@n) END TRY BEGIN CATCH SELECT ERROR_NUMBER(),ERROR_STATE() END CATCH").split(';').next_back().unwrap(), "8116 8");
}

#[test]
fn openjson_converts_its_columns_like_the_server() {
    let mut s = session();
    for (sql, rows) in [
        (r#"SELECT * FROM OPENJSON('{"a":99999999999}') WITH(a char(3))"#, "999"),
        (r#"SELECT * FROM OPENJSON('{"a":"POINT(1 1)"}') WITH(a bit)"#, "E245.1"),
        (r#"SELECT * FROM OPENJSON('{"a":99999999999}') WITH(a binary(4))"#, "E13613.1"),
        (r#"SELECT * FROM OPENJSON('{"a":"A"}') WITH(a binary(4))"#, "E13612.5"),
        (r#"SELECT * FROM OPENJSON('{"a":{"b":1}}') WITH(a varchar(max))"#, "NULL"),
        (r#"SELECT * FROM OPENJSON(N'[1]') WITH()"#, "E102.1"),
        (r#"SELECT * FROM OPENJSON(N'[]','strict $.r')"#, "E13608.3"),
        (r#"SELECT * FROM OPENJSON(N'[]','strict $.r') WITH(a int)"#, "E13608.4"),
        (r#"SELECT TOP 1 value FROM OPENJSON(N'{"r":[]}')"#, "[]"),
    ] {
        assert_eq!(run(&mut s, sql), rows, "{sql}");
    }
}

#[test]
fn json_modify_changes_the_text_like_the_server() {
    let mut s = session();
    for (sql, rows) in [
        (r#"SELECT JSON_MODIFY('{"a":[1]}','$.b',CAST(12.5 AS money))"#, "E8116.1"),
        (r#"SELECT JSON_MODIFY('{"a":[1]}','$.b',CAST(1 AS bit))"#, r#"{"a":[1],"b":true}"#),
        (r#"SELECT JSON_MODIFY('{"a":[1]}','$.b',CAST(0.1 AS float))"#, r#"{"a":[1],"b":1.000000000000000e-001}"#),
        (r#"SELECT JSON_MODIFY(N'{"a":{"b":[1,{"c":"d"}]}}','append $.a.b',5)"#, r#"{"a":{"b":[1,{"c":"d"},5]}}"#),
        (r#"SELECT JSON_MODIFY(N'{"a":1}','$.""','new/')"#, r#"{"a":1,"":"new\/"}"#),
        (r#"SELECT JSON_MODIFY('{}','append $.b[3]',9),JSON_MODIFY('{}','$[0].a',9)"#, "{} {}"),
        (r#"SELECT JSON_MODIFY('{}','strict $.c.x',9)"#, "E13608.2"),
    ] {
        assert_eq!(run(&mut s, sql), rows, "{sql}");
    }
}

#[test]
fn json_texts_keep_their_mark_where_the_server_does() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t(id int, s nvarchar(50)) INSERT t VALUES(1,'[1]'),(2,'x')");
    run(&mut s, "CREATE FUNCTION f(@a nvarchar(max)) RETURNS TABLE AS RETURN SELECT JSON_QUERY(@a) x, @a y, JSON_ARRAY(1) z, (SELECT 1 a FOR JSON PATH) w");
    for (sql, rows) in [
        ("SELECT * FROM f('[1]') FOR JSON PATH", r#"[{"x":[1],"y":"[1]","z":[1],"w":[{"a":1}]}]"#),
        ("SELECT JSON_ARRAY(x),JSON_ARRAY(y) FROM f('[1]')", r#"[[1]] ["[1]"]"#),
        ("SELECT CONVERT(nvarchar(max),JSON_QUERY('[1]')) k FOR JSON PATH", r#"[{"k":"[1]"}]"#),
        // JSON_QUERY of a short text: every value of the expression is written as JSON.
        ("SELECT COALESCE(s,JSON_QUERY('[1]')) k FROM t ORDER BY id FOR JSON PATH", r#"[{"k":[1]},{"k":x}]"#),
        ("SELECT 'z' k UNION ALL SELECT JSON_QUERY('[1]') FOR JSON PATH", r#"[{"k":z},{"k":[1]}]"#),
        ("SELECT N'z' k UNION ALL SELECT JSON_QUERY('[1]') FOR JSON PATH", r#"[{"k":"z"},{"k":"[1]"}]"#),
        ("SELECT k FROM (SELECT N'z' k UNION ALL SELECT JSON_QUERY('[1]')) d FOR JSON PATH", r#"[{"k":z},{"k":[1]}]"#),
        ("SELECT k FROM (SELECT CAST('q' AS nvarchar(4000)) k UNION ALL SELECT JSON_QUERY('[1]')) d FOR JSON PATH", r#"[{"k":"q"},{"k":"[1]"}]"#),
    ] {
        assert_eq!(run(&mut s, sql), rows, "{sql}");
    }
}

#[test]
fn json_and_xml_write_a_variant_by_its_base_type() {
    let mut s = session();
    for (value, json, array, xml) in [
        ("CAST(1.5 AS float)", "1.500000000000000e+000", "\"1.500000000000000e+000\"", "1.500000000000000e+000"),
        ("CAST('2020-01-02T03:04:05' AS datetime)", "\"2020-01-02T03:04:05\"", "\"2020-01-02T03:04:05\"", "2020-01-02T03:04:05"),
        ("CAST('03:04' AS time(0))", "\"03:04:00\"", "\"03:04:00\"", "03:04:00"),
        ("CAST(1.5 AS money)", "1.5000", "\"1.5000\"", "1.5000"),
        ("CAST(1 AS bit)", "true", "\"1\"", "1"),
        ("0x0102", "\"AQI=\"", "\"AQI=\"", "AQI="),
        ("'x'", "\"x\"", "\"x\"", "x"),
    ] {
        let v = format!("CAST({value} AS sql_variant)");
        assert_eq!(run(&mut s, &format!("SELECT {v} k,(SELECT {v} z FOR JSON PATH) q FOR JSON PATH")), format!(r#"[{{"k":{json},"q":[{{"z":{json}}}]}}]"#));
        assert_eq!(run(&mut s, &format!("SELECT JSON_ARRAY({v})")), format!("[{array}]"));
        assert_eq!(run(&mut s, &format!("SELECT {v} k FOR XML PATH")), format!("<row><k>{xml}</k></row>"));
    }
    assert_eq!(run(&mut s, "SELECT JSON_ARRAY(CAST(0x0102 AS image)),(SELECT CAST(0x0102 AS image) z FOR JSON PATH)"), r#"["AQI="] [{"z":"AQI="}]"#);
}

#[test]
fn only_a_query_of_its_own_returns_a_document() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t(a int, b nvarchar(max))");
    for (clause, number) in [("FOR JSON PATH", 13602), ("FOR XML PATH", 6819), ("FOR XML PATH,TYPE", 6819)] {
        for sql in [
            format!("SELECT 7 INSERT t(b) SELECT 1 a {clause}"), format!("INSERT nosuch(b) SELECT nosuch {clause}"),
            format!("SELECT 1 a INTO #z {clause}"), format!("DECLARE c CURSOR FOR SELECT 1 a {clause}"),
            format!("BEGIN TRY INSERT t(b) SELECT 1 a {clause} END TRY BEGIN CATCH SELECT 1 END CATCH"),
        ] {
            assert_eq!(run(&mut s, &sql), format!("E{number}.1"), "{sql}");
        }
        assert_eq!(run(&mut s, &format!("DECLARE @x int SELECT @x=1 {clause}")), "E6819.3");
        for sql in [
            format!("SELECT (SELECT 1 a UNION SELECT 5 {clause})"), format!("CREATE VIEW v(x) AS SELECT 1 a UNION SELECT 5 {clause}"),
            format!("SELECT * FROM (SELECT 1 a EXCEPT SELECT 5 {clause}) d(x)"),
        ] {
            assert_eq!(run(&mut s, &sql), "E1086.1", "{sql}");
        }
    }
    assert_eq!(run(&mut s, "INSERT t(b) VALUES((SELECT 1 a FOR JSON PATH)) SELECT b FROM t"), r#"[{"a":1}]"#);
}

#[test]
fn the_types_json_and_vector_come_with_a_later_version() {
    let mut s = session();
    for (sql, error) in [
        ("DECLARE @x json='1' SELECT 1", "E2715.3"), ("CREATE TABLE q(a int, b json)", "E2715.6"), ("SELECT CAST('1' AS json)", "E243.1"),
        ("DECLARE @x vector(3)", "E2715.3"), ("CREATE TABLE q(a vector(3))", "E2715.6"), ("CREATE PROC p @a json AS SELECT 1", "E2715.3"),
        ("DECLARE @x foo(3,2)", "E2715.3"), ("SELECT CAST(1 AS foo(3))", "E243.1"),
    ] {
        assert_eq!(run(&mut s, sql), error, "{sql}");
    }
    run(&mut s, "CREATE TYPE json FROM int");
    assert_eq!(run(&mut s, "DECLARE @x json=5 SELECT @x+1"), "6");
    assert_eq!(run(&mut s, "DECLARE @x json(3)"), "E2716.3");
}

#[test]
fn an_aggregate_in_a_subquery_groups_the_query_that_has_its_columns() {
    let mut s = session();
    run(&mut s, "CREATE TABLE t(id int, g int) INSERT t VALUES(1,1),(2,1),(3,2)");
    for value in ["(SELECT MAX(t.id))", "1+(SELECT MAX(t.id))", "(SELECT MAX(t.id)+1)", "(SELECT (SELECT MAX(t.id)))", "(SELECT MAX(t.id) FROM (VALUES(1)) v(x))"] {
        assert_eq!(run(&mut s, &format!("SELECT {value} q FROM t ORDER BY id")), "E8127.1", "{value}");
        assert_eq!(run(&mut s, &format!("SELECT {value} q, t.id FROM t")), "E8120.1", "{value}");
        assert_eq!(run(&mut s, &format!("SELECT t.id FROM t ORDER BY {value}")), "E8120.1", "{value}");
    }
    assert_eq!(run(&mut s, "SELECT 1+(SELECT MAX(t.id)) q FROM t"), "4");
}

#[test]
fn zeros_at_the_end_do_not_make_a_binary_value_different() {
    let mut s = session();
    run(&mut s, "CREATE TABLE b(i int,v varbinary(8),m varbinary(max),f binary(4))
        INSERT b VALUES(1,0x01,0x01,0x01),(2,0x0100,0x0100,0x0100),(3,0x010000,0x010000,0x010001),(4,0x,0x,0x),(5,0x00,0x00,0x00),(6,0x0000,0x0000,0x0000),(7,NULL,NULL,NULL),(8,0x02,0x02,0x02)");
    for (c, groups, common, rest, ranks) in [
        ("v", 4, 1, 3, "5;5;5;2;2;2;1;8"),
        ("m", 4, 1, 3, "5;5;5;2;2;2;1;8"),
        ("f", 5, 0, 4, "5;5;7;2;2;2;1;8"),
    ] {
        for (sql, count) in [
            (format!("SELECT DISTINCT {c} FROM b"), groups),
            (format!("SELECT DISTINCT {c},1 x FROM b"), groups),
            (format!("SELECT DISTINCT TOP 100 {c} FROM b ORDER BY {c}"), groups),
            (format!("SELECT {c} FROM b UNION SELECT {c} FROM b"), groups),
            (format!("SELECT {c} FROM b GROUP BY {c}"), groups),
            (format!("SELECT {c} FROM b WHERE i<3 INTERSECT SELECT {c} FROM b WHERE i>2"), common),
            (format!("SELECT {c} FROM b EXCEPT SELECT {c} FROM b WHERE i=1"), rest),
        ] {
            assert_eq!(run(&mut s, &format!("SELECT COUNT(*) FROM ({sql}) d")), count.to_string(), "{sql}");
        }
        assert_eq!(run(&mut s, &format!("SELECT RANK() OVER(ORDER BY {c}) FROM b ORDER BY i")), ranks);
    }
    assert_eq!(run(&mut s, "SELECT x.i,y.i FROM b x JOIN b y ON x.v=y.v WHERE x.i<3 ORDER BY 1,2"), "1 1;1 2;1 3;2 1;2 2;2 3");
    assert_eq!(run(&mut s, "SELECT i FROM b WHERE v IS NOT DISTINCT FROM 0x01 ORDER BY i"), "1;2;3");
    assert_eq!(run(&mut s, "SELECT COUNT(*) FROM (SELECT 0x01 a UNION SELECT 0x0100 UNION SELECT 0x02) d"), "2");
}

#[test]
fn a_unique_key_ignores_zeros_at_the_end_of_a_binary_value() {
    let mut s = session();
    for (name, make) in [("#t", "CREATE TABLE #t("), ("dbo.t", "CREATE TABLE dbo.t("), ("@t", "DECLARE @t TABLE(")] {
        for (key, error) in [
            ("v varbinary(8) PRIMARY KEY)", 2627), ("v varbinary(8) UNIQUE)", 2627),
            ("v varbinary(8),INDEX ix UNIQUE(v))", 2601), ("v binary(4) PRIMARY KEY)", 2627),
        ] {
            let drop = if name == "@t" { String::new() } else { format!(" DROP TABLE {name}") };
            assert_eq!(run(&mut s, &format!("{make}{key} INSERT {name} VALUES(0x01) BEGIN TRY INSERT {name} VALUES(0x0100) END TRY
                BEGIN CATCH SELECT ERROR_NUMBER() END CATCH INSERT {name} VALUES(0x02) SELECT COUNT(*) FROM {name}{drop}")),
                format!("{error};2"), "{make}{key}");
        }
    }
    run(&mut s, "CREATE TABLE q(v varbinary(8) NOT NULL,k int) INSERT q VALUES(0x01,1),(0x0100,2),(0x02,3)");
    assert_eq!(run(&mut s, "CREATE UNIQUE INDEX uq ON q(v)"), "E1505.1");
    assert_eq!(run(&mut s, "CREATE UNIQUE INDEX uq ON q(v) WHERE k>1"), "");
    assert_eq!(run(&mut s, "INSERT q VALUES(0x0200,5)"), "E2601.1");
    assert_eq!(run(&mut s, "INSERT q VALUES(0x0200,0)"), "");
    run(&mut s, "DROP INDEX uq ON q DELETE q WHERE k IN(0,2)");
    assert_eq!(run(&mut s, "ALTER TABLE q ADD CONSTRAINT pq PRIMARY KEY(v)"), "");
    assert_eq!(run(&mut s, "UPDATE q SET v=v+0x00 SELECT v,k FROM q ORDER BY k"), "0x0100 1;0x0200 3");
    assert_eq!(run(&mut s, "UPDATE q SET v=0x07"), "E2627.1");
    run(&mut s, "CREATE TABLE g(v varbinary(8)) CREATE UNIQUE INDEX ug ON g(v) WITH(IGNORE_DUP_KEY=ON)");
    assert_eq!(run(&mut s, "INSERT g VALUES(0x01),(0x0100),(0x02) SELECT COUNT(*) FROM g"), "2");
    assert_eq!(run(&mut s, "INSERT g VALUES(0x0200),(0x03) SELECT COUNT(*) FROM g"), "3");
}
