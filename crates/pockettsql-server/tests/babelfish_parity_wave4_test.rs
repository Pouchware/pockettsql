use std::sync::Arc;

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, ResultSet};

fn first_rs(outputs: Vec<ExecOutput>) -> ResultSet {
    outputs
        .into_iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .expect("expected at least one ResultSet")
}

fn all_rs(outputs: Vec<ExecOutput>) -> Vec<ResultSet> {
    outputs
        .into_iter()
        .filter_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .collect()
}

#[test]
fn wave4_upstream_babelfish_openjson_scenarios() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(Arc::clone(&instance));
    let mut sess = engine.open_session("master", "sa").unwrap();

    // BABEL-OPENJSON: default key/value/type + quoted nested path + lax/strict
    let rs_default = first_rs(
        sess.execute_batch(
            r#"SELECT [key], value, [type] FROM OPENJSON(N'{"a":null,"b":"a","c":1,"d":true,"e":[1,2],"f":{"name":"John"}}') ORDER BY [key];"#,
        )
        .unwrap(),
    );
    assert_eq!(rs_default.rows.len(), 6);
    assert_eq!(rs_default.rows[0][0].to_display_string(), "a");
    assert!(rs_default.rows[0][1].is_null());
    assert_eq!(rs_default.rows[0][2].as_i64().unwrap(), Some(0));
    assert_eq!(rs_default.rows[2][2].as_i64().unwrap(), Some(2));
    assert_eq!(rs_default.rows[3][1].to_display_string(), "true");
    assert_eq!(rs_default.rows[3][2].as_i64().unwrap(), Some(3));
    assert_eq!(rs_default.rows[4][2].as_i64().unwrap(), Some(4));
    assert_eq!(rs_default.rows[5][2].as_i64().unwrap(), Some(5));

    // Double-quoted key in path: $.path.to."sub-object"
    let rs_quoted = first_rs(
        sess.execute_batch(
            r#"SELECT [key], value FROM OPENJSON(N'{"path":{"to":{"sub-object":["en-GB","de-AT"]}}}', N'$.path.to."sub-object"');"#,
        )
        .unwrap(),
    );
    assert_eq!(rs_quoted.rows.len(), 2);
    assert_eq!(rs_quoted.rows[0][1].to_display_string(), "en-GB");
    assert_eq!(rs_quoted.rows[1][1].to_display_string(), "de-AT");

    // lax missing / scalar path returns empty rows; strict raises Msg 13611/13608; invalid JSON raises Msg 13609
    let rs_lax = first_rs(
        sess.execute_batch("SELECT * FROM OPENJSON(N'{\"obj\":{\"a\":1}}', N'lax $.a');")
            .unwrap(),
    );
    assert!(rs_lax.rows.is_empty());

    let err_strict_miss = sess
        .execute_batch("SELECT * FROM OPENJSON(N'{\"obj\":{\"a\":1}}', N'strict $.a');")
        .unwrap_err();
    assert_eq!(err_strict_miss.number, 13608);

    let err_strict_scalar = sess
        .execute_batch("SELECT * FROM OPENJSON(N'{\"a\":1}', N'strict $.a');")
        .unwrap_err();
    assert_eq!(err_strict_scalar.number, 13611);

    let err_bad_json = sess
        .execute_batch("SELECT * FROM OPENJSON(N'{\"a\"') WITH (a NVARCHAR(20));")
        .unwrap_err();
    assert_eq!(err_bad_json.number, 13609);

    // Variable @path + WITH schema + scalar array element extraction '$' + truncation
    let rs_var_path = first_rs(
        sess.execute_batch(
            r#"
            DECLARE @json NVARCHAR(MAX) = N'{"obj":{"a":1}}';
            DECLARE @path NVARCHAR(MAX) = N'$.obj';
            SELECT * FROM OPENJSON(@json, @path) WITH (a NVARCHAR(20));
            "#,
        )
        .unwrap(),
    );
    assert_eq!(rs_var_path.rows[0][0].to_display_string(), "1");

    let rs_scalar_arr = first_rs(
        sess.execute_batch(
            r#"SELECT a_col FROM OPENJSON(N'[1,2,"hello world",true,null]') WITH (a_col VARCHAR(5) '$');"#,
        )
        .unwrap(),
    );
    assert_eq!(rs_scalar_arr.rows.len(), 5);
    assert_eq!(rs_scalar_arr.rows[0][0].to_display_string(), "1");
    assert_eq!(rs_scalar_arr.rows[2][0].to_display_string(), "hello");
    assert_eq!(rs_scalar_arr.rows[3][0].to_display_string(), "true");
    assert!(rs_scalar_arr.rows[4][0].is_null());

    // AS JSON valid (scalar becomes NULL, array/object preserved) & invalid Msg 13618
    let rs_as_json = first_rs(
        sess.execute_batch(
            r#"SELECT name FROM OPENJSON(N'[{"a":1},[1,2],"scalar"]', N'$') WITH (name NVARCHAR(MAX) '$' AS JSON);"#,
        )
        .unwrap(),
    );
    assert_eq!(rs_as_json.rows.len(), 3);
    assert_eq!(rs_as_json.rows[0][0].to_display_string(), r#"{"a":1}"#);
    assert_eq!(rs_as_json.rows[1][0].to_display_string(), "[1,2]");
    assert!(rs_as_json.rows[2][0].is_null());

    let err_as_json = sess
        .execute_batch(
            r#"SELECT * FROM OPENJSON(N'{"a":{"x":1}}') WITH (obj NVARCHAR(20) '$' AS JSON);"#,
        )
        .unwrap_err();
    assert_eq!(err_as_json.number, 13618);
}

#[test]
fn wave4_upstream_babelfish_spcursor_and_iso_types() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(Arc::clone(&instance));
    let mut sess = engine.open_session("master", "sa").unwrap();

    // BABEL-SPCURSOR.sql table types (including DOUBLE PRECISION) & ISO synonyms
    sess.execute_batch(
        r#"
        CREATE TABLE babel_cursor_t1 (
            i INT,
            d DOUBLE PRECISION,
            c CHARACTER VARYING(10),
            nc NATIONAL CHARACTER VARYING(10),
            decv DEC(10, 2),
            bv BINARY VARYING(8),
            u UNIQUEIDENTIFIER,
            v SQL_VARIANT
        );
        INSERT INTO babel_cursor_t1 VALUES (1, 1.5, 'a', N'n1', 10.25, 0x0102, '1E984725-C51C-4BF4-9960-E1C80E27ABA0', 1);
        INSERT INTO babel_cursor_t1 VALUES (2, 2.5, 'bb', N'n2', 20.50, 0x0304, '2E984725-C51C-4BF4-9960-E1C80E27ABA0', 22.22);
        INSERT INTO babel_cursor_t1 VALUES (3, 3.5, 'ccc', N'n3', 30.75, 0x0506, '3E984725-C51C-4BF4-9960-E1C80E27ABA0', 'cccc');
        "#,
    )
    .unwrap();

    let sets = all_rs(
        sess.execute_batch(
            r#"
            DECLARE @cursor_handle INT;
            EXEC sp_cursoropen @cursor_handle OUTPUT, N'SELECT i, d, c, u FROM babel_cursor_t1 ORDER BY i', 1, 8193;
            EXEC sp_cursorfetch @cursor_handle, 2, 0, 1; -- NEXT -> row 1
            EXEC sp_cursorfetch @cursor_handle, 2, 0, 1; -- NEXT -> row 2
            EXEC sp_cursorfetch @cursor_handle, 4, 0, 1; -- PREV -> row 1
            EXEC sp_cursorfetch @cursor_handle, 8, 0, 1; -- LAST -> row 3
            EXEC sp_cursorfetch @cursor_handle, 16, 2, 1; -- ABSOLUTE 2 -> row 2
            EXEC sp_cursorclose @cursor_handle;
            "#,
        )
        .unwrap(),
    );
    assert!(sets.len() >= 5);
    let r_next1 = sets.iter().find(|r| r.rows.len() == 1 && r.columns.len() == 4).unwrap();
    assert_eq!(r_next1.columns[0].name, "i");
    let fetch_first_vals: Vec<i64> = sets
        .iter()
        .filter(|r| r.columns.len() == 4 && r.rows.len() == 1)
        .map(|r| r.rows[0][0].as_i64().unwrap().unwrap())
        .collect();
    assert_eq!(fetch_first_vals, vec![1, 2, 1, 3, 2]);
}

#[test]
fn wave4_upstream_babelfish_identity_sequence_attimezone_and_implicit_tran() {
    let instance = Instance::in_memory().unwrap();
    let engine = Engine::new(Arc::clone(&instance));
    let mut sess = engine.open_session("master", "sa").unwrap();

    // BABEL-1056 + BABEL-SEQUENCE: per-table IDENTITY_INSERT + proc + TINYINT/negative increment
    sess.execute_batch(
        r#"
        CREATE SCHEMA [Babelfish_1056];
        GO
        CREATE TABLE [Babelfish_1056].[employees] (
            person_id INT IDENTITY PRIMARY KEY,
            firstname NVARCHAR(20),
            salary MONEY
        );
        GO
        CREATE PROCEDURE dbo.p_employee_insert @fname NVARCHAR(20), @sal MONEY AS
        BEGIN
            DECLARE @next_pers_id INT;
            SELECT @next_pers_id = COALESCE(MAX(person_id), 0) + 1 FROM [Babelfish_1056].[employees];
            INSERT INTO [Babelfish_1056].[employees] (person_id, firstname, salary)
            VALUES (@next_pers_id, @fname, @sal);
        END;
        GO
        SET IDENTITY_INSERT [Babelfish_1056].[employees] ON;
        EXEC dbo.p_employee_insert @fname = N'First', @sal = 123.12;
        EXEC dbo.p_employee_insert @fname = N'Second', @sal = 456.78;
        SET IDENTITY_INSERT [Babelfish_1056].[employees] OFF;
        INSERT INTO [Babelfish_1056].[employees] (firstname, salary) VALUES (N'Third', 999.00);
        "#,
    )
    .unwrap();
    let rs_emp = first_rs(
        sess.execute_batch("SELECT person_id, firstname FROM [Babelfish_1056].[employees] ORDER BY person_id;")
            .unwrap(),
    );
    assert_eq!(rs_emp.rows.len(), 3);
    assert_eq!(rs_emp.rows[0][0].as_i64().unwrap(), Some(1));
    assert_eq!(rs_emp.rows[1][0].as_i64().unwrap(), Some(2));
    assert_eq!(rs_emp.rows[2][0].as_i64().unwrap(), Some(3));

    // Negative identity increment
    sess.execute_batch(
        r#"
        CREATE TABLE dbo.seq_neg (id INT IDENTITY(1, -1) PRIMARY KEY, v INT);
        INSERT INTO dbo.seq_neg (v) VALUES (10), (20), (30);
        "#,
    )
    .unwrap();
    let rs_neg = first_rs(
        sess.execute_batch("SELECT id FROM dbo.seq_neg ORDER BY v;").unwrap(),
    );
    let ids: Vec<i64> = rs_neg.rows.iter().map(|r| r[0].as_i64().unwrap().unwrap()).collect();
    assert_eq!(ids, vec![1, 0, -1]);

    // ATTIMEZONE.sql: chained AT TIME ZONE + NULL + dynamic @tz variable
    let rs_tz = first_rs(
        sess.execute_batch(
            r#"
            DECLARE @lvDate DATETIME = '2021-01-01 12:00:00';
            DECLARE @testzone NVARCHAR(128) = N'Central European Standard Time';
            SELECT
                CONVERT(VARCHAR(32), (@lvDate AT TIME ZONE 'US Eastern Standard Time' AT TIME ZONE 'UTC'), 120) AS ChainedUtc,
                (NULL AT TIME ZONE 'Eastern Standard Time') AS NullDt,
                (CAST('2022-10-29 20:01:00' AS DATETIME2) AT TIME ZONE NULL) AS NullTz,
                DATEPART(TZOFFSET, (CAST('2022-06-15 12:00:00' AS DATETIME) AT TIME ZONE @testzone)) AS CestOffset;
            "#,
        )
        .unwrap(),
    );
    assert_eq!(rs_tz.rows[0][0].to_display_string(), "2021-01-01 17:00:00 +00:00");
    assert!(rs_tz.rows[0][1].is_null());
    assert!(rs_tz.rows[0][2].is_null());
    assert_eq!(rs_tz.rows[0][3].as_i64().unwrap(), Some(120));

    // ddl_UDDT_UDTT + TestSimpleErrorsWithImplicitTran + pltsql unary expressions
    sess.execute_batch(
        r#"
        CREATE SCHEMA shc_test;
        GO
        CREATE TYPE shc_test.test3 FROM INT NOT NULL;
        CREATE TYPE dbo.InventoryItem AS TABLE (
            [Name] NVARCHAR(50) NOT NULL PRIMARY KEY,
            Price DECIMAL(18, 4) NULL
        );
        CREATE TABLE dbo.simpleErrorTable (
            a VARCHAR(15) UNIQUE,
            c INT PRIMARY KEY,
            d CHAR(15) DEFAULT 'Whoops!',
            g NUMERIC(4,1) CHECK (g >= 103.5),
            t shc_test.test3
        );
        "#,
    )
    .unwrap();

    // Verify implicit transaction + constraint errors (2627 PK, 547 CHECK, 515 NOT NULL)
    let imp_sets = all_rs(
        sess.execute_batch(
            r#"
            SET IMPLICIT_TRANSACTIONS ON;
            INSERT INTO dbo.simpleErrorTable (a, c, g, t) VALUES ('ok1', 1, 105.0, 7);
            SELECT @@TRANCOUNT AS BeforeRollback;
            ROLLBACK;
            SET IMPLICIT_TRANSACTIONS OFF;
            SELECT @@TRANCOUNT AS AfterRollback, (SELECT COUNT(*) FROM dbo.simpleErrorTable) AS CntAfter;
            "#,
        )
        .unwrap(),
    );
    assert_eq!(imp_sets[0].rows[0][0].as_i64().unwrap(), Some(1));
    assert_eq!(imp_sets[1].rows[0][0].as_i64().unwrap(), Some(0));
    assert_eq!(imp_sets[1].rows[0][1].as_i64().unwrap(), Some(0));

    // Duplicate PK -> 2627, CHECK violation -> 547, unary +-@b
    sess.execute_batch("INSERT INTO dbo.simpleErrorTable (a, c, g, t) VALUES ('u1', 10, 105.0, 1);")
        .unwrap();
    let e_pk = sess
        .execute_batch("INSERT INTO dbo.simpleErrorTable (a, c, g, t) VALUES ('u2', 10, 105.0, 1);")
        .unwrap_err();
    assert_eq!(e_pk.number, 2627);
    let e_chk = sess
        .execute_batch("INSERT INTO dbo.simpleErrorTable (a, c, g, t) VALUES ('u3', 11, 50.0, 1);")
        .unwrap_err();
    assert_eq!(e_chk.number, 547);

    let rs_expr = first_rs(
        sess.execute_batch(
            r#"
            DECLARE @a INT = (23 + 45), @b INT = 2;
            SET @a = @b + @a + 1 +-@b;
            SELECT @a AS ExprVal;
            "#,
        )
        .unwrap(),
    );
    assert_eq!(rs_expr.rows[0][0].as_i64().unwrap(), Some(69));
}
