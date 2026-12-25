//! Whole sessions with the answers of SQL Server 2022. Each line of a file in
//! `recorded` has a batch and its answer. The answer is null where the
//! difference is described in docs/correctness.md. Such a batch only runs.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlError};

fn message(kind: &str, e: &SqlError, lines: &mut Vec<String>) {
    lines.push(format!("{kind} {}/{}/{} {}", e.number, e.severity, e.state, e.message));
    // A connection sends this summary after the error.
    if let Some(summary) = e.constraint_summary() {
        message(kind, &summary, lines);
    }
    if let Some(next) = &e.trailing_info {
        message(if next.severity > 10 { "ERR" } else { "INFO" }, next, lines);
    }
}

/// Names that the server generates end with a random number.
fn without_numbers(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("__") {
        let (before, after) = rest.split_at(at + 2);
        out.push_str(before);
        let digits = after.bytes().take_while(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b)).count();
        if (8..=16).contains(&digits) {
            out.push('X');
            rest = &after[digits..];
        } else {
            rest = after;
        }
    }
    let stage1 = (out + rest).replace("gold_1", "gold_N");
    // Table variable names in tempdb carry a random 8-hex-digit suffix (`tempdb.dbo.#BAA573FE`).
    let mut out2 = String::with_capacity(stage1.len());
    let mut rest2 = stage1.as_str();
    while let Some(at) = rest2.find("tempdb.dbo.#") {
        let (before, after) = rest2.split_at(at + "tempdb.dbo.#".len());
        out2.push_str(before);
        let digits = after.bytes().take_while(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b)).count();
        if digits == 8 {
            out2.push('X');
            rest2 = &after[digits..];
        } else {
            rest2 = after;
        }
    }
    out2 + rest2
}

fn answer(s: &mut Session, sql: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for output in s.execute_batch_stream(sql) {
        match output {
            ExecOutput::ResultSet(r) | ExecOutput::Unfinished(r) => lines.extend(r.rows.iter().map(|row| format!("ROW {}",
                row.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(" | ")))),
            ExecOutput::RowCount { count, .. } => lines.push(format!("DONE {count}")),
            ExecOutput::Message(e) => message("INFO", &e, &mut lines),
            ExecOutput::Error(e) => message("ERR", &e, &mut lines),
            _ => {}
        }
    }
    // The server adds this message when it sends the error to the client.
    lines.retain(|line| !line.starts_with("INFO 3621/"));
    lines.iter().map(|line| without_numbers(line)).collect()
}

/// Nested modules need the stack that a connection of the server has.
fn replay(text: &'static str) {
    let run = std::thread::Builder::new().stack_size(64 << 20).spawn(move || replay_all(text)).unwrap();
    if let Err(panic) = run.join() {
        std::panic::resume_unwind(panic);
    }
}

/// Run each session in a database of its own.
fn replay_all(text: &str) {
    let (mut session, mut set, mut step, mut wrong) = (None, String::new(), 0, Vec::new());
    for line in text.lines() {
        let line: serde_json::Value = serde_json::from_str(line).unwrap();
        if let Some(name) = line.get("set") {
            let engine = Engine::new(Instance::in_memory().unwrap());
            engine.open_session("master", "sa").unwrap().execute_batch("CREATE DATABASE gold_1").unwrap();
            session = Some(engine.open_session("gold_1", "sa").unwrap());
            (set, step) = (name.as_str().unwrap().to_owned(), 0);
            continue;
        }
        let sql = line[0].as_str().unwrap();
        let found = answer(session.as_mut().unwrap(), sql);
        if let Some(expected) = line[1].as_array() {
            let expected: Vec<&str> = expected.iter().map(|l| l.as_str().unwrap()).collect();
            if found != expected {
                wrong.push(format!("{set} {step}: {sql}\n  server {expected:?}\n  here   {found:?}"));
            }
        }
        step += 1;
    }
    assert!(wrong.is_empty(), "{} differences\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn change_tracking() {
    replay(include_str!("recorded/change_tracking.jsonl"));
}

#[test]
fn temporary_tables_of_all_sessions() {
    replay(include_str!("recorded/global_temporary_tables.jsonl"));
}

#[test]
fn foreign_keys_of_binary_columns() {
    replay(include_str!("recorded/binary_foreign_keys.jsonl"));
}

#[test]
fn database_options() {
    replay(include_str!("recorded/database_options.jsonl"));
}

#[test]
fn extended_properties() {
    replay(include_str!("recorded/extended_properties.jsonl"));
}

#[test]
fn recursive_triggers() {
    replay(include_str!("recorded/recursive_triggers.jsonl"));
}

#[test]
fn rows_that_exchange_their_keys() {
    replay(include_str!("recorded/swapped_keys.jsonl"));
}

#[test]
fn columns_that_wait_for_the_order() {
    replay(include_str!("recorded/late_columns.jsonl"));
}

#[test]
fn cursors() {
    replay(include_str!("recorded/cursors.jsonl"));
}

#[test]
fn errors_inside_functions() {
    replay(include_str!("recorded/function_errors.jsonl"));
}

#[test]
fn views_over_missing_or_changed_tables() {
    replay(include_str!("recorded/broken_views.jsonl"));
}

#[test]
fn conditions_known_before_the_statement_runs() {
    replay(include_str!("recorded/constant_conditions.jsonl"));
}

#[test]
fn writes_that_read_a_computed_column() {
    replay(include_str!("recorded/computed_columns.jsonl"));
}

#[test]
fn change_data_capture() {
    replay(include_str!("recorded/change_data_capture.jsonl"));
}

#[test]
fn instead_of_triggers_and_cascading_keys() {
    replay(include_str!("recorded/cascading_triggers.jsonl"));
}

#[test]
fn user_default_schemas() {
    replay(include_str!("recorded/user_default_schemas.jsonl"));
}

#[test]
fn module_execution_context() {
    replay(include_str!("recorded/module_execution_context.jsonl"));
}

#[test]
fn metadata_visibility() {
    replay(include_str!("recorded/metadata_visibility.jsonl"));
}

fn format_col_spec(col: &pockettsql_types::ColumnMeta) -> String {
    use pockettsql_types::SqlType;
    let bang = if col.nullable { "" } else { "!" };
    let spec = match &col.sql_type {
        SqlType::Int => "int(4,10,255)".into(),
        SqlType::BigInt => "bigint(8,19,255)".into(),
        SqlType::SmallInt => "smallint(2,5,255)".into(),
        SqlType::TinyInt => "tinyint(1,3,255)".into(),
        SqlType::Bit => "bit(1,255,255)".into(),
        SqlType::Float => "float(8,15,255)".into(),
        SqlType::Real => "real(4,7,255)".into(),
        SqlType::DateTime => "datetime(8,23,3)".into(),
        SqlType::DateTimeOffset(s) => format!("datetimeoffset(10,255,{s})"),
        SqlType::Decimal { precision, scale } => format!("decimal(17,{precision},{scale})"),
        SqlType::UniqueIdentifier => "uniqueidentifier(16,255,255)".into(),
        SqlType::SqlVariant => "sql_variant(8009,255,255)".into(),
        SqlType::Image => "image(2147483647,255,255)".into(),
        SqlType::NVarChar(None) => "nvarchar(2147483647,255,255)".into(),
        SqlType::NVarChar(Some(n)) => format!("nvarchar({n},255,255)"),
        SqlType::VarChar(None) => "varchar(2147483647,255,255)".into(),
        SqlType::VarChar(Some(n)) => format!("varchar({n},255,255)"),
        SqlType::NChar(n) => format!("nchar({n},255,255)"),
        SqlType::Char(n) => format!("char({n},255,255)"),
        SqlType::VarBinary(None) => "varbinary(2147483647,255,255)".into(),
        SqlType::VarBinary(Some(n)) => format!("varbinary({n},255,255)"),
        SqlType::Binary(n) => format!("binary({n},255,255)"),
        other => format!("{other:?}"),
    };
    format!("{}:{spec}{bang}", col.name)
}

#[test]
fn system_catalog_views() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    engine.open_session("master", "sa").unwrap().execute_batch("CREATE DATABASE gold_1").unwrap();
    let mut session = engine.open_session("gold_1", "sa").unwrap();
    let mut wrong = Vec::new();
    for line in include_str!("recorded/system_catalog_views.jsonl").lines() {
        let entry: serde_json::Value = serde_json::from_str(line).unwrap();
        let sql = entry[0].as_str().unwrap();
        let expected: Vec<&str> = entry[1].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        match session.execute_batch(sql) {
            Ok(outputs) => {
                let cols = outputs.into_iter().find_map(|o| match o {
                    ExecOutput::ResultSet(r) => Some(r.columns.iter().map(format_col_spec).collect::<Vec<_>>()),
                    _ => None,
                });
                let found = cols.unwrap_or_default();
                let found_refs: Vec<&str> = found.iter().map(String::as_str).collect();
                if found_refs != expected {
                    wrong.push(format!("{sql}\n  server {expected:?}\n  here   {found_refs:?}"));
                }
            }
            Err(err) => wrong.push(format!("{sql}\n  error: {err}")),
        }
    }
    assert!(wrong.is_empty(), "{} view mismatches\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn constants_of_two_types() {
    replay(include_str!("recorded/constant_values.jsonl"));
}

#[test]
fn constants_in_a_case_sensitive_database() {
    let engine = pockettsql_engine::Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch("CREATE DATABASE cs COLLATE Latin1_General_CS_AS").unwrap();
    session.execute_batch("USE cs; CREATE TABLE t(a int); INSERT t VALUES(1),(2)").unwrap();
    // The rows of SQL Server 2022.
    for (condition, rows) in [("'a'='A'", 0), ("a=1 OR 'a'='A'", 1), ("a=1 OR 'a' IN ('A','B')", 1), ("NOT ('a'='A')", 2), ("'a' IS DISTINCT FROM 'A'", 2)] {
        let out = session.execute_batch(&format!("SELECT a FROM t WHERE {condition}")).unwrap();
        let found = out.iter().find_map(|o| match o {
            pockettsql_types::ExecOutput::ResultSet(set) => Some(set.rows.len()),
            _ => None,
        });
        assert_eq!(found, Some(rows), "{condition}");
    }
}

#[test]
fn constant_in_list_decimal_preserves_not_null() {
    let engine = pockettsql_engine::Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch("CREATE TABLE t(n int NULL); INSERT t VALUES(NULL),(2)").unwrap();
    let out = session
        .execute_batch("SELECT CASE WHEN 1 IN (1.0) THEN 1 ELSE 0 END, CASE WHEN 1 IN (1.0) THEN 1 ELSE n END FROM t")
        .unwrap();
    let rs = out.iter().find_map(|o| match o {
        pockettsql_types::ExecOutput::ResultSet(set) => Some(set),
        _ => None,
    }).expect("expected result set");
    assert_eq!(rs.columns.len(), 2);
    assert!(!rs.columns[0].nullable, "col 0 must be NOT NULL");
    assert!(!rs.columns[1].nullable, "col 1 (CASE WHEN 1 IN (1.0) THEN 1 ELSE n END) must be NOT NULL");
}

#[test]
fn sql_server_2022_pass2_parity_rules() {
    let engine = pockettsql_engine::Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    // 1. TOP + OFFSET in same query -> 10741/15/2
    let out = answer(&mut s, "SELECT TOP 1 1 ORDER BY 1 OFFSET 0 ROWS");
    assert_eq!(out, vec!["ERR 10741/15/2 A TOP can not be used in the same query or sub-query as a OFFSET."]);
    // 2. DATEDIFF / DATEDIFF_BIG iso_week & tzoffset -> 9806 state 1 (non-legacy) / state 2 (datetime)
    let out = answer(&mut s, "SELECT DATEDIFF(iso_week, '2024-01-01', '2024-01-08')");
    assert_eq!(out, vec!["ERR 9806/16/1 The datepart iso_week is not supported by date function datediff."]);
    let out = answer(&mut s, "SELECT DATEDIFF(iso_week, CAST('2024-01-01' AS datetime), CAST('2024-01-08' AS datetime))");
    assert_eq!(out, vec!["ERR 9806/16/2 The datepart iso_week is not supported by date function datediff."]);
    // 3. sp_rename in doomed transaction -> 3930/16/1
    let out = answer(&mut s, "SET XACT_ABORT ON; BEGIN TRAN; BEGIN TRY SELECT 1/0 END TRY BEGIN CATCH EXEC sp_rename 'nosuch', 'b' END CATCH; IF @@TRANCOUNT>0 ROLLBACK");
    assert_eq!(out.last().map(String::as_str), Some("ERR 3930/16/1 The current transaction cannot be committed and cannot support operations that write to the log file. Roll back the transaction."));
    s.execute_batch("IF @@TRANCOUNT>0 ROLLBACK; SET XACT_ABORT OFF").unwrap();
    // 4. SET DATEFIRST "2" -> 2743/16/3
    let out = answer(&mut s, "SET DATEFIRST \"2\"");
    assert_eq!(out, vec!["ERR 2743/16/3 SET DATEFIRST option requires integer parameter."]);
    // 5. EXEC rejects NEXT VALUE FOR as argument -> 102/15/1
    let out = answer(&mut s, "EXEC sp_executesql N'SELECT 1', N'', NEXT VALUE FOR s");
    assert_eq!(out, vec!["ERR 102/15/1 Incorrect syntax near 'NEXT'."]);
    // 6. Duplicate PRIMARY KEY on one column -> 8148 + 8110
    let out = answer(&mut s, "CREATE TABLE #pk2(a int PRIMARY KEY PRIMARY KEY)");
    assert_eq!(out, vec![
        "ERR 8148/16/1 More than one column PRIMARY KEY constraint specified for column 'a', table '#pk2'.",
        "ERR 8110/16/1 Cannot add multiple PRIMARY KEY constraints to table '#pk2'.",
    ]);
    // 7. varchar(5,2) -> 2724/16/4
    let out = answer(&mut s, "CREATE TABLE #vc2(a varchar(5,2))");
    assert_eq!(out, vec!["ERR 2724/16/4 Parameter or variable 'a' has an invalid data type."]);
    // 8. HAS_PERMS_BY_NAME with unknown permission -> NULL
    let out = answer(&mut s, "SELECT HAS_PERMS_BY_NAME(NULL, NULL, 'NOSUCH_PERM'), HAS_PERMS_BY_NAME(NULL, NULL, 'SELECT')");
    assert_eq!(out, vec!["ROW NULL | 1", "DONE 1"]);
    // 9. ROUND(-1e-5, -1, 1) -> positive 0
    let out = answer(&mut s, "SELECT CAST(ROUND(-1e-5, -1, 1) AS varchar(30))");
    assert_eq!(out, vec!["ROW 0", "DONE 1"]);
    // 10. COALESCE(nchar(2), char(5)) pads to nchar(5) (DATALENGTH = 10, LEN(... + N'x') = 6)
    let out = answer(&mut s, "SELECT DATALENGTH(COALESCE(CAST(N'a' AS nchar(2)), CAST('b' AS char(5)))), LEN(COALESCE(CAST(N'a' AS nchar(2)), CAST('b' AS char(5))) + N'x')");
    assert_eq!(out, vec!["ROW 10 | 6", "DONE 1"]);
}

#[test]
fn sequences_metadata_and_ddl() {
    replay(include_str!("recorded/sequences_metadata_ddl.jsonl"));
}

#[test]
fn froid_inlining_and_structural_unread_columns() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    engine.open_session("master", "sa").unwrap().execute_batch("CREATE DATABASE froid_u").unwrap();
    let mut s = engine.open_session("froid_u", "sa").unwrap();

    // Setup tables and functions
    s.execute_batch(
        "CREATE TABLE a(id int, x int); INSERT a VALUES(1,2),(2,0),(3,NULL);
         CREATE TABLE b(id int, x int); INSERT b VALUES(1,1),(2,3);",
    ).unwrap();
    s.execute_batch("CREATE FUNCTION f_top(@p int) RETURNS TABLE AS RETURN SELECT TOP 1 id, 10/x z FROM a WHERE id=@p ORDER BY id").unwrap();
    s.execute_batch("CREATE FUNCTION f_top_outer(@p int) RETURNS TABLE AS RETURN SELECT TOP 1 id, 10/@p z FROM a ORDER BY id").unwrap();
    s.execute_batch("CREATE FUNCTION f_bad(@n int) RETURNS int AS BEGIN DECLARE @r int SELECT @r=a FROM nosuch RETURN @r END").unwrap();
    s.execute_batch("CREATE FUNCTION f_ea(@n int) RETURNS int WITH EXECUTE AS OWNER AS BEGIN DECLARE @r int SELECT @r=a FROM nosuch RETURN @r END").unwrap();

    // 1. Unread column pruning: CTE COUNT(*), same-name alias, derived table, DISTINCT preservation, inline TVF with TOP
    assert_eq!(answer(&mut s, "WITH c AS (SELECT id, 10/x z FROM a) SELECT COUNT(*) FROM c"), vec!["ROW 3", "DONE 1"]);
    assert_eq!(answer(&mut s, "WITH c AS (SELECT id, 10/x x FROM a) SELECT COUNT(*) FROM c"), vec!["ROW 3", "DONE 1"]);
    assert_eq!(answer(&mut s, "WITH c AS (SELECT id, 10/x z FROM a) SELECT id FROM c ORDER BY id"), vec!["ROW 1", "ROW 2", "ROW 3", "DONE 3"]);
    assert_eq!(answer(&mut s, "WITH c AS (SELECT DISTINCT id, 10/x z FROM a) SELECT COUNT(*) FROM c"), vec!["ERR 8134/16/1 Divide by zero error encountered."]);
    assert_eq!(answer(&mut s, "SELECT COUNT(*) FROM (SELECT DISTINCT id FROM (SELECT id, 10/x z FROM a) d) q"), vec!["ROW 3", "DONE 1"]);
    assert_eq!(answer(&mut s, "SELECT COUNT(*) FROM (SELECT DISTINCT id, 10/x z FROM a) q"), vec!["ERR 8134/16/1 Divide by zero error encountered."]);
    assert_eq!(answer(&mut s, "SELECT COUNT(*) FROM (SELECT id, 10/x z FROM a) q"), vec!["ROW 3", "DONE 1"]);
    assert_eq!(answer(&mut s, "SELECT b.id FROM b CROSS APPLY f_top(b.id) q ORDER BY b.id"), vec!["ROW 1", "ROW 2", "DONE 2"]);
    assert_eq!(answer(&mut s, "SELECT b.id FROM b OUTER APPLY f_top(b.id) q ORDER BY b.id"), vec!["ROW 1", "ROW 2", "DONE 2"]);
    assert_eq!(answer(&mut s, "SELECT a.id FROM a CROSS APPLY f_top_outer(a.x) q ORDER BY a.id"), vec!["ROW 1", "ROW 2", "ROW 3", "DONE 3"]);

    // 2. Froid scalar UDF inlining pre-pass respects TSQL_SCALAR_UDF_INLINING and compat level
    assert_eq!(
        answer(&mut s, "SELECT dbo.f_ea(1)"),
        vec!["ERR 208/16/1 Invalid object name 'nosuch'."]
    );
    assert_eq!(
        answer(&mut s, "SELECT dbo.f_bad(1)"),
        vec![
            "ERR 208/16/1 Invalid object name 'nosuch'.",
            "ERR 208/16/1 Invalid object name 'nosuch'.",
        ]
    );
    s.execute_batch("ALTER DATABASE SCOPED CONFIGURATION SET TSQL_SCALAR_UDF_INLINING = OFF").unwrap();
    assert_eq!(
        answer(&mut s, "SELECT dbo.f_bad(1)"),
        vec!["ERR 208/16/1 Invalid object name 'nosuch'."]
    );
    s.execute_batch("ALTER DATABASE SCOPED CONFIGURATION SET TSQL_SCALAR_UDF_INLINING = ON").unwrap();
    s.execute_batch("ALTER DATABASE froid_u SET COMPATIBILITY_LEVEL = 140").unwrap();
    assert_eq!(
        answer(&mut s, "SELECT dbo.f_bad(1)"),
        vec!["ERR 208/16/1 Invalid object name 'nosuch'."]
    );
    s.execute_batch("ALTER DATABASE froid_u SET COMPATIBILITY_LEVEL = 160").unwrap();
    assert_eq!(
        answer(&mut s, "SELECT dbo.f_ea(1)"),
        vec!["ERR 208/16/1 Invalid object name 'nosuch'."]
    );
    assert_eq!(
        answer(&mut s, "SELECT dbo.f_bad(1)"),
        vec![
            "ERR 208/16/1 Invalid object name 'nosuch'.",
            "ERR 208/16/1 Invalid object name 'nosuch'.",
        ]
    );
}
