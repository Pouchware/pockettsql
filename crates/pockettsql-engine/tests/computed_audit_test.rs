//! Adversarial regression tests for computed-column DML (`INSERT`, `UPDATE`,
//! `MERGE`), `tsql_is_read`, and `ALTER SCHEMA ... TRANSFER` parsing (findings #1-#19).
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn engine() -> std::sync::Arc<Engine> {
    Engine::new(Instance::in_memory().unwrap())
}

fn session() -> Session {
    engine().open_session("master", "sa").unwrap()
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<SqlValue>> {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    out.into_iter()
        .flat_map(|o| match o {
            ExecOutput::ResultSet(r) => r.rows,
            ExecOutput::Error(e) => panic!("{sql}: {e:?}"),
            _ => Vec::new(),
        })
        .collect()
}

fn error_num(s: &mut Session, sql: &str) -> i32 {
    match s.execute_batch(sql) {
        Err(e) => e.number,
        Ok(out) => out
            .iter()
            .find_map(|o| match o {
                ExecOutput::Error(e) => Some(e.number),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{sql}: expected error, got {out:?}")),
    }
}

/// Finding #1: `INSERT ... SELECT` into a table with a non-persisted computed column
/// must preserve exact SQL Server types and values without AST literal loss.
#[test]
fn insert_select_preserves_types_on_computed_column_table() {
    let mut s = session();
    // Heterogeneous sql_variant UNION ALL + base type preservation (TinyInt, SmallInt, Bit, VarChar vs NVarChar)
    s.execute_batch(
        "CREATE TABLE p_var (i INT, v SQL_VARIANT, d AS 1/i);
         INSERT p_var (i, v)
         SELECT 0, CAST(CAST(1 AS INT) AS SQL_VARIANT)
         UNION ALL SELECT 0, CAST('a' AS VARCHAR(1))
         UNION ALL SELECT 0, CAST(2 AS TINYINT)
         UNION ALL SELECT 0, CAST(3 AS SMALLINT)
         UNION ALL SELECT 0, CAST(1 AS BIT)
         UNION ALL SELECT 0, CAST(N'u' AS NVARCHAR(1));",
    )
    .unwrap();
    let base_types = rows(
        &mut s,
        "SELECT CAST(SQL_VARIANT_PROPERTY(v, 'BaseType') AS NVARCHAR(30)) FROM p_var ORDER BY 1",
    );
    let mut got: Vec<String> = base_types
        .into_iter()
        .map(|r| r[0].to_display_string())
        .collect();
    got.sort();
    assert_eq!(got, vec!["bit", "int", "nvarchar", "smallint", "tinyint", "varchar"]);

    // DATEFORMAT dmy must NOT break DATETIME2 -> DATETIME conversion on spooled INSERT ... SELECT
    s.execute_batch(
        "SET DATEFORMAT dmy;
         CREATE TABLE p_dt (i INT, dt DATETIME, t VARCHAR(30), d AS 1/i);
         INSERT p_dt (i, dt, t)
         SELECT 0, CAST('2024-05-25' AS DATETIME2), CAST('12:34:56' AS TIME);",
    )
    .unwrap();
    let dt_rows = rows(&mut s, "SELECT CONVERT(VARCHAR(10), dt, 23), t FROM p_dt");
    assert_eq!(dt_rows.len(), 1);
    assert_eq!(dt_rows[0][0].to_display_string(), "2024-05-25");
    assert!(
        dt_rows[0][1].to_display_string().starts_with("12:34:56"),
        "TIME must not gain 1900-01-01 prefix: {:?}",
        dt_rows[0][1]
    );

    // VARCHAR vs NVARCHAR byte length must not be doubled to UTF-16LE
    s.execute_batch(
        "CREATE TABLE p_bin (i INT, v SQL_VARIANT, b VARBINARY(20), d AS 1/i);
         INSERT p_bin (i, v, b) SELECT 0, CAST('abc' AS VARCHAR(3)), CONVERT(VARBINARY(20), CAST('abc' AS VARCHAR(3)));",
    )
    .unwrap();
    let bin_rows = rows(&mut s, "SELECT DATALENGTH(v), b FROM p_bin");
    assert_eq!(bin_rows[0][0], SqlValue::Int(3));
    assert_eq!(bin_rows[0][1], SqlValue::Binary(b"abc".to_vec()));

    // REAL precision & large BIGINT preservation
    s.execute_batch(
        "CREATE TABLE p_num (i INT, r REAL, bg BIGINT, d AS 1/i);
         INSERT p_num (i, r, bg) SELECT 0, CAST(0.1 AS REAL), CAST(5000000000 AS BIGINT);",
    )
    .unwrap();
    let num_rows = rows(&mut s, "SELECT r, bg FROM p_num");
    assert_eq!(num_rows[0][0], SqlValue::Real(0.1f32));
    assert_eq!(num_rows[0][1], SqlValue::BigInt(5_000_000_000));
}

/// Finding #2: `INSERT ... SELECT` with >32,766 cells must not hit SQLite variable limit.
#[test]
fn insert_select_large_row_count_does_not_hit_sqlite_var_limit() {
    let mut s = session();
    s.execute_batch(
        "CREATE TABLE p_big (i INT, s INT, d AS 1/i);
         WITH n AS (
             SELECT 1 AS x
             UNION ALL
             SELECT x + 1 FROM n WHERE x < 17000
         )
         INSERT p_big (i, s) SELECT x, x FROM n OPTION (MAXRECURSION 0);",
    )
    .unwrap();
    let count = rows(&mut s, "SELECT COUNT(*), MIN(i), MAX(s) FROM p_big");
    assert_eq!(
        count,
        vec![vec![SqlValue::Int(17000), SqlValue::Int(1), SqlValue::Int(17000)]]
    );
}

/// Finding #3: `UPDATE TOP (n)` / `SET ROWCOUNT n` on a table with a non-persisted
/// computed column must not duplicate `WHERE` outside `IN (... LIMIT n)`.
#[test]
fn update_top_and_rowcount_do_not_evaluate_where_twice() {
    let mut s = session();
    s.execute_batch(
        "CREATE TABLE p_top (i INT, s INT, d AS 1/i);
         INSERT p_top VALUES (0, 1);",
    )
    .unwrap();
    // TOP (0) with failing WHERE must not evaluate 1/i = 1
    s.execute_batch("UPDATE TOP (0) p_top SET s = 9 WHERE 1/i = 1;").unwrap();
    assert_eq!(rows(&mut s, "SELECT s FROM p_top"), vec![vec![SqlValue::Int(1)]]);

    // TOP (0) referencing computed column d in WHERE must not fail either
    s.execute_batch("UPDATE TOP (0) p_top SET s = 9 WHERE d = 0;").unwrap();
    assert_eq!(rows(&mut s, "SELECT s FROM p_top"), vec![vec![SqlValue::Int(1)]]);

    // TOP (1) and SET ROWCOUNT 1 when first row satisfies WHERE d = 0 and second row has i = 0
    s.execute_batch(
        "CREATE TABLE p_top2 (i INT, s INT, d AS 1/i);
         INSERT p_top2 VALUES (2, 1), (0, 1);
         UPDATE TOP (1) p_top2 SET s = 9 WHERE d = 0;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT i, s FROM p_top2 ORDER BY i"),
        vec![
            vec![SqlValue::Int(0), SqlValue::Int(1)],
            vec![SqlValue::Int(2), SqlValue::Int(9)],
        ]
    );

    s.execute_batch(
        "SET ROWCOUNT 1;
         UPDATE p_top2 SET s = 7 WHERE d = 0;
         SET ROWCOUNT 0;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT i, s FROM p_top2 ORDER BY i"),
        vec![
            vec![SqlValue::Int(0), SqlValue::Int(1)],
            vec![SqlValue::Int(2), SqlValue::Int(7)],
        ]
    );
}

/// Findings #4, #9, #10, #11, #14: `MERGE` computed column tracking across
/// CTE/VIEW aliases, hidden columns, subqueries, aliased targets, and window/within-group exprs.
#[test]
fn merge_computed_column_tracking() {
    let mut s = session();
    s.execute_batch(
        "CREATE TABLE p_m (i INT, s INT, d AS 10/i);
         INSERT p_m VALUES (2, 1), (0, 1);",
    )
    .unwrap();

    // #4: CTE aliases computed column d as x -> must evaluate 10/2 = 5 (NOT NULL)
    s.execute_batch(
        "WITH c(i, s, x) AS (SELECT i, s, d FROM p_m)
         MERGE c USING (VALUES (2)) z(i) ON c.i = z.i
         WHEN MATCHED THEN UPDATE SET s = c.x;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT s FROM p_m WHERE i = 2"),
        vec![vec![SqlValue::Int(5)]]
    );
    // And with i = 0 through the same aliased CTE -> must raise ERR 8134 (NOT silent NULL)
    assert_eq!(
        error_num(
            &mut s,
            "WITH c(i, s, x) AS (SELECT i, s, d FROM p_m)
             MERGE c USING (VALUES (0)) z(i) ON c.i = z.i
             WHEN MATCHED THEN UPDATE SET s = c.x;"
        ),
        8134
    );

    // #14: CTE hides base computed column d; source has column d -> must NOT raise ERR 8134
    s.execute_batch(
        "CREATE TABLE v_m (i INT, d INT);
         INSERT v_m VALUES (0, 42);
         WITH c AS (SELECT i, s FROM p_m)
         MERGE c USING v_m ON c.i = v_m.i
         WHEN MATCHED THEN UPDATE SET s = d;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT s FROM p_m WHERE i = 0"),
        vec![vec![SqlValue::Int(42)]]
    );

    // #9: Subquery `(SELECT 5)` must not falsely match short column name `d` via Debug formatting
    s.execute_batch(
        "MERGE p_m USING (VALUES (0)) z(i) ON p_m.i = z.i
         WHEN MATCHED THEN UPDATE SET s = (SELECT 5);",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT s FROM p_m WHERE i = 0"),
        vec![vec![SqlValue::Int(5)]]
    );

    // #10: Target aliased as `x`, source aliased as `p_m` -> `p_m.d` is source, NOT target
    s.execute_batch(
        "MERGE p_m AS x USING v_m AS p_m ON x.i = p_m.i
         WHEN MATCHED THEN UPDATE SET s = p_m.d;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT s FROM p_m WHERE i = 0"),
        vec![vec![SqlValue::Int(42)]]
    );

    // #11: Target computed column referenced inside OVER(...) must be evaluated, not NULL
    s.execute_batch(
        "CREATE TABLE p_win (i INT, s INT, d AS 10/i);
         INSERT p_win VALUES (2, 1);
         MERGE p_win USING (VALUES (2)) z(i) ON p_win.i = z.i
         WHEN MATCHED THEN UPDATE SET s = (SELECT SUM(v) OVER (ORDER BY p_win.d) FROM (VALUES (7)) t(v));",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT s FROM p_win WHERE i = 2"),
        vec![vec![SqlValue::Int(7)]]
    );
    // And with i = 0 in OVER (ORDER BY p_win.d), must evaluate p_win.d -> ERR 8134
    s.execute_batch("INSERT p_win VALUES (0, 1);").unwrap();
    assert_eq!(
        error_num(
            &mut s,
            "MERGE p_win USING (VALUES (0)) z(i) ON p_win.i = z.i
             WHEN MATCHED THEN UPDATE SET s = (SELECT SUM(v) OVER (ORDER BY p_win.d) FROM (VALUES (7)) t(v));"
        ),
        8134
    );
}

/// Findings #5, #6, #15: `computed.rs` escaped quotes, scoped aliases, and CTE named like column.
#[test]
fn computed_is_read_escaped_quotes_scopes_and_cte_names() {
    let mut s = session();
    // #5: Escaped double quote in table name and alias
    s.execute_batch(
        r#"CREATE TABLE [a"b] (i INT, d AS 10/i);
           INSERT [a"b] VALUES (2);
           CREATE TABLE q_esc (a INT);
           INSERT q_esc SELECT d FROM [a"b];
           INSERT q_esc SELECT [x"y].d FROM [a"b] AS [x"y];"#,
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT a FROM q_esc"),
        vec![vec![SqlValue::Int(5)], vec![SqlValue::Int(5)]]
    );

    // #6: Same alias `x` reused in inner EXISTS subquery on target table `p`
    s.execute_batch(
        "CREATE TABLE p_sc (i INT, s INT, d AS 1/i);
         INSERT p_sc VALUES (0, 1);
         CREATE TABLE v_sc (i INT, d AS 20/i);
         INSERT v_sc VALUES (4);
         INSERT p_sc (i, s) VALUES (0, (SELECT x.d FROM v_sc AS x WHERE x.i = 4 AND EXISTS (SELECT 1 FROM p_sc AS x WHERE x.i = 0)));",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT i, s FROM p_sc ORDER BY s"),
        vec![
            vec![SqlValue::Int(0), SqlValue::Int(1)],
            vec![SqlValue::Int(0), SqlValue::Int(5)],
        ]
    );

    // #15: CTE named `d` matching computed column name `d`
    s.execute_batch(
        "WITH d AS (SELECT 99 AS a)
         INSERT p_sc (i, s) SELECT 0, a FROM d;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT MAX(s) FROM p_sc"),
        vec![vec![SqlValue::Int(99)]]
    );
}

/// Finding #7: Compile-time error ordering (207/213/271/1097/206/257), MSTVFs, and IDENTITY_INSERT 515 vs 339.
#[test]
fn insert_select_compile_errors_mstvf_and_identity_insert() {
    let mut s = session();
    s.execute_batch(
        "CREATE TABLE p_err (id INT IDENTITY(1,1), i INT NOT NULL, s INT, d AS 1/i);
         INSERT p_err (i, s) VALUES (0, 1);",
    )
    .unwrap();

    // Compile-time errors must precede runtime 1/0 in SELECT
    assert_eq!(error_num(&mut s, "INSERT p_err (nosuch) SELECT 1/0"), 207);
    assert_eq!(error_num(&mut s, "INSERT p_err (i) SELECT 1, 1/0"), 121);
    assert_eq!(error_num(&mut s, "INSERT p_err SELECT 1/0"), 213);
    assert_eq!(error_num(&mut s, "INSERT p_err (i, d) SELECT 1/0, 1"), 271);
    assert_eq!(
        error_num(&mut s, "INSERT p_err (i) SELECT 1 INTO #nope WHERE 1 = 0"),
        1097
    );
    let xml_err = error_num(
        &mut s,
        "INSERT p_err (i) SELECT CAST('<a/>' AS XML) WHERE 1 = 0",
    );
    assert!(
        xml_err == 206 || xml_err == 257,
        "expected 206 or 257, got {xml_err}"
    );

    // SET IDENTITY_INSERT ON + INSERT ... SELECT NULL must give 515 (NOT 339)
    assert_eq!(
        error_num(
            &mut s,
            "SET IDENTITY_INSERT p_err ON;
             INSERT p_err (id, i) SELECT NULL, 1;"
        ),
        515
    );
    s.execute_batch("SET IDENTITY_INSERT p_err OFF;").unwrap();

    // MSTVF source in INSERT ... SELECT into computed-column table
    s.execute_batch(
        "CREATE FUNCTION dbo.my_mstvf() RETURNS @t TABLE (a INT, b INT)
         AS BEGIN
             INSERT @t VALUES (0, 77);
             RETURN;
         END;",
    )
    .unwrap();
    s.execute_batch("INSERT p_err (i, s) SELECT a, b FROM dbo.my_mstvf();")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT MAX(s) FROM p_err"),
        vec![vec![SqlValue::Int(77)]]
    );
}

/// Finding #8: `INSERT TOP`, `INSERT VALUES (subquery)`, synonyms, foreign DBs, and other-session `##` tables.
#[test]
fn insert_and_update_computed_via_top_subquery_synonym_foreign_and_global_temp() {
    let eng = engine();
    let mut s = eng.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE p8 (i INT, s INT, d AS 1/i);
         INSERT p8 VALUES (0, 1), (2, 2);
         CREATE SYNONYM sp8 FOR p8;",
    )
    .unwrap();

    // INSERT TOP (1)
    s.execute_batch("INSERT TOP (1) p8 (i, s) SELECT 0, d FROM p8 WHERE i = 2;")
        .unwrap();
    // INSERT VALUES (subquery reading p8.d)
    s.execute_batch("INSERT p8 (i, s) VALUES (0, (SELECT d FROM p8 WHERE i = 2));")
        .unwrap();
    // Synonym INSERT
    s.execute_batch("INSERT sp8 (i, s) SELECT 0, d FROM p8 WHERE i = 2;")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT COUNT(*) FROM p8 WHERE i = 0 AND s = 0"),
        vec![vec![SqlValue::Int(3)]]
    );

    // Foreign DB INSERT & UPDATE (both autocommit and inside transaction)
    s.execute_batch(
        "CREATE DATABASE other_comp_db;
         USE other_comp_db;
         CREATE TABLE dbo.pf (i INT, s INT, d AS 1/i);
         INSERT dbo.pf VALUES (0, 1), (2, 2);
         USE master;
         BEGIN TRAN;
         INSERT other_comp_db.dbo.pf (i, s) SELECT 0, d FROM other_comp_db.dbo.pf WHERE i = 2;
         UPDATE other_comp_db.dbo.pf SET s = d WHERE i = 2;
         COMMIT;",
    )
    .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT i, s FROM other_comp_db.dbo.pf ORDER BY i, s"
        ),
        vec![
            vec![SqlValue::Int(0), SqlValue::Int(0)],
            vec![SqlValue::Int(0), SqlValue::Int(1)],
            vec![SqlValue::Int(2), SqlValue::Int(0)],
        ]
    );

    // Other-session global temp table `##g_comp`
    let mut s2 = eng.open_session("master", "sa").unwrap();
    s2.execute_batch(
        "CREATE TABLE ##g_comp (i INT, s INT, d AS 1/i);
         INSERT ##g_comp VALUES (0, 1), (2, 2);",
    )
    .unwrap();
    s.execute_batch(
        "INSERT ##g_comp (i, s) SELECT 0, d FROM ##g_comp WHERE i = 2;
         UPDATE ##g_comp SET s = d WHERE i = 2;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT i, s FROM ##g_comp ORDER BY i, s"),
        vec![
            vec![SqlValue::Int(0), SqlValue::Int(0)],
            vec![SqlValue::Int(0), SqlValue::Int(1)],
            vec![SqlValue::Int(2), SqlValue::Int(0)],
        ]
    );
}

/// Finding #12: `UPDATE @table_var` on a table variable with a non-persisted computed column
/// must work in a READ_ONLY database and must not materialize a DB write transaction.
#[test]
fn update_table_variable_with_computed_col_does_not_write_db() {
    let mut s = session();
    s.execute_batch(
        "CREATE DATABASE ro_tv_db;
         ALTER DATABASE ro_tv_db SET READ_ONLY;
         USE ro_tv_db;
         BEGIN TRAN;
         DECLARE @t TABLE (i INT, s INT, d AS 1/i);
         INSERT @t (i, s) VALUES (0, 1), (2, 2);
         UPDATE @t SET s = 5 WHERE i = 0;
         UPDATE @t SET s = d WHERE i = 2;
         ROLLBACK;
         SELECT 1;",
    )
    .unwrap();
}

/// Finding #17: `NEXT VALUE FOR` interleaving when both `SELECT` and `DEFAULT NEXT VALUE FOR`
/// use the same sequence on a computed-column table.
#[test]
fn insert_select_preserves_sequence_interleaving() {
    let mut s = session();
    s.execute_batch(
        "CREATE SEQUENCE dbo.seq_comp AS INT START WITH 1 INCREMENT BY 1;
         CREATE TABLE p_seq (
             i INT,
             explicit_seq INT,
             default_seq INT DEFAULT NEXT VALUE FOR dbo.seq_comp,
             d AS 1/i
         );
         INSERT p_seq (i, explicit_seq)
         SELECT 0, NEXT VALUE FOR dbo.seq_comp
         FROM (VALUES (1), (2)) v(x);",
    )
    .unwrap();
    // In SQL Server, all references to NEXT VALUE FOR on the same sequence in one
    // row (SELECT + omitted DEFAULT) receive the SAME value per row: (1, 1), (2, 2).
    // (The old AST VALUES materialization ran SELECT first and DEFAULT second, giving (1, 3), (2, 4).)
    assert_eq!(
        rows(
            &mut s,
            "SELECT explicit_seq, default_seq FROM p_seq ORDER BY explicit_seq"
        ),
        vec![
            vec![SqlValue::Int(1), SqlValue::Int(1)],
            vec![SqlValue::Int(2), SqlValue::Int(2)],
        ]
    );
}

/// Findings #13 & #18: `ALTER SCHEMA ... TRANSFER` syntax checks for `END CONVERSATION`,
/// trailing reserved keyword at EOF, and stray `CATCH`.
#[test]
fn alter_schema_transfer_parsing_edge_cases() {
    let mut s = session();
    s.execute_batch("CREATE SCHEMA ss;").unwrap();
    s.execute_batch("CREATE TABLE dbo.t_as (a INT);").unwrap();

    // #13: `END CONVERSATION` must NOT be accepted without `;` after ALTER SCHEMA ... TRANSFER
    let err_end_conv = error_num(
        &mut s,
        "DECLARE @h UNIQUEIDENTIFIER = NEWID(); ALTER SCHEMA ss TRANSFER dbo.t_as END CONVERSATION @h",
    );
    assert!(
        err_end_conv == 102 || err_end_conv == 156,
        "expected syntax error, got {err_end_conv}"
    );

    // #18: Single trailing reserved keyword at EOF must emit ERR 156 (not ERR 102)
    assert_eq!(
        error_num(&mut s, "ALTER SCHEMA ss TRANSFER dbo.t_as COMMIT"),
        156
    );
    // And stray CATCH must report syntax error near CATCH (not swallow it)
    let err_catch = error_num(&mut s, "ALTER SCHEMA ss TRANSFER dbo.t_as CATCH");
    assert!(
        err_catch == 102 || err_catch == 156,
        "expected syntax error on stray CATCH, got {err_catch}"
    );

    // Valid inside BEGIN TRY ... END TRY without semicolon
    s.execute_batch(
        "BEGIN TRY ALTER SCHEMA ss TRANSFER dbo.t_as END TRY BEGIN CATCH END CATCH;",
    )
    .unwrap();
}

/// Finding #19: Swapped unique-key `UPDATE` on a table with a non-persisted computed column
/// (`i = 0`, `d AS 1/i`) must use `image_columns` in `update_in_order` and succeed.
#[test]
fn update_swapped_unique_key_on_computed_column_table() {
    let mut s = session();
    s.execute_batch(
        "CREATE TABLE p_uk (k INT UNIQUE, i INT, d AS 1/i);
         INSERT p_uk (k, i) VALUES (1, 0), (2, 0);
         UPDATE p_uk SET k = 3 - k;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT k, i FROM p_uk ORDER BY k"),
        vec![
            vec![SqlValue::Int(1), SqlValue::Int(0)],
            vec![SqlValue::Int(2), SqlValue::Int(0)],
        ]
    );
}
