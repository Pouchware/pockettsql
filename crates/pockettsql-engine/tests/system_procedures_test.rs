//! System procedures, application locks, the session context, text of modules
//! and deep statements, as measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, ResultSet, SqlType, stack};

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

fn sets(s: &mut Session, sql: &str) -> Vec<ResultSet> {
    s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")).into_iter()
        .filter_map(|o| match o { ExecOutput::ResultSet(set) => Some(set), _ => None }).collect()
}

fn text(set: &ResultSet) -> String {
    set.rows.iter().map(|r| r.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>().join("|")
}

fn rows(s: &mut Session, sql: &str) -> String {
    text(sets(s, sql).last().unwrap())
}

fn error(s: &mut Session, sql: &str) -> i32 {
    match s.execute_batch(sql) {
        Err(e) => e.number,
        Ok(out) => out.iter().find_map(|o| match o { ExecOutput::Error(e) => Some(e.number), _ => None })
            .unwrap_or_else(|| panic!("{sql}: no error")),
    }
}

#[test]
fn help_describes_an_object() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.p(a int NOT NULL CONSTRAINT pkp PRIMARY KEY, b varchar(5) CONSTRAINT dfp DEFAULT 'x', CONSTRAINT ckp CHECK (a > 0));
        CREATE TABLE dbo.c(x int CONSTRAINT fkc REFERENCES dbo.p(a) ON DELETE CASCADE);").unwrap();
    let help = sets(&mut s, "EXEC sp_help 'dbo.p'");
    assert!(text(&help[0]).starts_with("p dbo user table"), "{}", text(&help[0]));
    assert_eq!(help[1].rows.len(), 2);
    assert_eq!(text(&help[2]), "No identity column defined. NULL NULL NULL");
    assert!(text(help.last().unwrap()).contains("master.dbo.c: fkc"));
    assert_eq!(rows(&mut s, "EXEC sp_helpindex 'dbo.p'"), "pkp clustered, unique, primary key located on PRIMARY a");
    let constraints = sets(&mut s, "EXEC sp_helpconstraint 'dbo.c', 'nomsg'");
    assert_eq!(text(&constraints[0]),
        "FOREIGN KEY fkc Cascade No Action Enabled Is_For_Replication x|            REFERENCES master.dbo.p (a)");
    for (call, number) in [
        ("sp_help 'dbo.nope'", 15009), ("sp_helpindex 'dbo.nope'", 15009), ("sp_helptext 'dbo.nope'", 15009),
        ("sp_helptext 'dbo.p'", 15197), ("sp_helptext 'dbo.p', 'zz'", 15645), ("sp_helptext 'dbo.p', 'a'", 15646),
        ("sp_helptext 'other.dbo.p'", 15250), ("sp_helptext", 201), ("sp_recompile 'dbo.nope'", 15165),
        ("sp_refreshview 'dbo.nope'", 15165), ("sp_spaceused 'dbo.nope'", 15009), ("sp_configure 'nope'", 15123),
        ("sp_executesql 'SELECT 1'", 214), ("sp_executesql NULL", 214),
    ] {
        assert_eq!(error(&mut s, &format!("EXEC {call}")), number, "{call}");
    }
}

#[test]
fn a_temporary_table_belongs_to_tempdb() {
    let mut s = session();
    s.execute_batch("CREATE TABLE #t(a int NOT NULL, b varchar(5))").unwrap();
    assert_eq!(rows(&mut s, "SELECT CASE WHEN OBJECT_ID('#t') IS NULL THEN 1 END, CASE WHEN OBJECT_ID('tempdb..#t') IS NULL THEN 1 END"), "1 NULL");
    assert_eq!(sets(&mut s, "EXEC tempdb..sp_help '#t'")[1].rows.len(), 2);
    assert_eq!(sets(&mut s, "EXEC tempdb..sp_columns '#t'")[0].rows.len(), 2);
    assert_eq!(rows(&mut s, "SELECT DB_NAME()"), "master");
}

#[test]
fn the_text_of_a_module_is_the_whole_batch() {
    let mut s = session();
    let definition = "CREATE VIEW dbo.v AS SELECT 1 AS a;  -- end\r\n";
    s.execute_batch(definition).unwrap();
    assert_eq!(rows(&mut s, "SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.v'))"), definition);
    assert_eq!(rows(&mut s, "EXEC sp_helptext 'dbo.v'"), definition);
}

#[test]
fn execute_takes_options() {
    let mut s = session();
    s.execute_batch("CREATE PROCEDURE dbo.o @a int AS SELECT @a AS a").unwrap();
    assert_eq!(rows(&mut s, "EXEC dbo.o 3 WITH RECOMPILE"), "3");
    let renamed = sets(&mut s, "EXEC dbo.o 3 WITH RECOMPILE, RESULT SETS ((z varchar(9)))");
    assert_eq!((renamed[0].columns[0].name.as_str(), &renamed[0].columns[0].sql_type), ("z", &SqlType::VarChar(Some(9))));
    for sql in ["EXEC dbo.o 3 WITH RECOMPILE, RECOMPILE", "EXEC dbo.o 3 WITH ENCRYPTION", "EXEC('SELECT 1') WITH RECOMPILE",
        "CREATE TABLE #i(a int); INSERT #i EXEC dbo.o 3 WITH RESULT SETS UNDEFINED", "EXEC('SELECT ' + 5)", "EXEC('SELECT 1' + CAST(1 AS varchar(5)))"] {
        assert_eq!(error(&mut s, sql), 102, "{sql}");
    }
}

#[test]
fn dynamic_text_joins_values_of_any_type() {
    let mut s = session();
    assert_eq!(rows(&mut s, "DECLARE @n int = 5, @none int; EXEC('SELECT ' + @n + ' AS a' + @none)"), "5");
    assert_eq!(rows(&mut s, "DECLARE @d decimal(5,2) = 1.5, @t date = '2024-01-02'; EXEC('SELECT ' + @d + ', ''' + @t + '''')"), "1.50 2024-01-02");
    assert_eq!(rows(&mut s, "EXEC('SELECT N''ş日''')"), "ş日");
    assert_eq!(rows(&mut s, "EXEC('EXEC sp_executesql N''SELECT @@NESTLEVEL''')"), "3");
}

#[test]
fn procedures_and_dynamic_texts_nest_to_level_32() {
    stack::spawn(|| {
        let mut s = session();
        s.execute_batch("CREATE PROCEDURE dbo.r AS EXEC('EXEC dbo.r')").unwrap();
        assert_eq!(error(&mut s, "EXEC dbo.r"), 217);
        assert_eq!(rows(&mut s, "SELECT @@NESTLEVEL"), "0");
    }).unwrap().join().unwrap();
}

#[test]
fn the_session_context_keeps_types() {
    let mut s = session();
    s.execute_batch("DECLARE @v decimal(5,2) = 1.5; EXEC sp_set_session_context 'k', @v; EXEC sp_set_session_context N'r', 7, @read_only = 1").unwrap();
    assert_eq!(rows(&mut s, "SELECT SQL_VARIANT_PROPERTY(SESSION_CONTEXT(N'k'), 'BaseType'), SESSION_CONTEXT(N'k'), SESSION_CONTEXT(N'K')"), "decimal 1.50 NULL");
    for (sql, number) in [
        ("EXEC sp_set_session_context 'r', 8", 15664), ("EXEC sp_set_session_context NULL, 8", 225),
        ("EXEC sp_set_session_context 'r'", 16903), ("EXEC sp_set_session_context '', 1", 15666),
        ("SELECT SESSION_CONTEXT('k')", 8116),
    ] {
        assert_eq!(error(&mut s, sql), number, "{sql}");
    }
}

#[test]
fn application_locks() {
    let mut s = session();
    let get = |rest: &str| format!("DECLARE @r int; EXEC @r = sp_getapplock {rest}; SELECT @r");
    assert_eq!(rows(&mut s, &get("'a', 'Exclusive', 'Session'")), "0");
    assert_eq!(rows(&mut s, &get("'a', 'Shared', 'Session'")), "0");
    assert_eq!(rows(&mut s, "SELECT APPLOCK_MODE('public', 'a', 'Session'), APPLOCK_MODE('public', 'A', 'Session'), APPLOCK_MODE('dbo', 'a', 'Session')"),
        "Exclusive NoLock NoLock");
    // The procedure tells what is wrong and returns.
    for rest in ["'a', 'S', 'Session'", "'a', 'Shared'", "'a', 'Shared', 'Bad'", "NULL, 'Shared', 'Session'", "'a', 'Shared', 'Session', -5"] {
        assert_eq!(rows(&mut s, &get(rest)), "-999", "{rest}");
    }
    for (sql, number) in [
        ("EXEC sp_releaseapplock 'never', 'Session'", 1223), ("EXEC sp_releaseapplock 'never'", 3918),
        ("SELECT APPLOCK_MODE('public', 'a', 'Transaction')", 3918), ("SELECT APPLOCK_MODE('nobody', 'a', 'Session')", 1202),
        ("SELECT APPLOCK_TEST('public', 'a', 'bad', 'Session')", 1225), ("SELECT APPLOCK_TEST('public', 'a', 'Shared', 'bad')", 1226),
    ] {
        assert_eq!(error(&mut s, sql), number, "{sql}");
    }
    assert_eq!(rows(&mut s, "BEGIN TRAN; EXEC sp_getapplock 'e', 'Exclusive'; SAVE TRAN p; EXEC sp_getapplock 'f', 'Exclusive'; ROLLBACK TRAN p;
        SELECT APPLOCK_MODE('public', 'e', 'Transaction'), APPLOCK_MODE('public', 'f', 'Transaction'); COMMIT"), "Exclusive NoLock");
}

#[test]
fn instead_of_triggers_and_check_option_exclude_each_other() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.b(id int)").unwrap();
    s.execute_batch("CREATE VIEW dbo.k AS SELECT id FROM dbo.b WHERE id > 0 WITH CHECK OPTION").unwrap();
    s.execute_batch("CREATE VIEW dbo.n AS SELECT id FROM dbo.b").unwrap();
    assert_eq!(error(&mut s, "CREATE TRIGGER dbo.t1 ON dbo.k INSTEAD OF INSERT AS RETURN"), 2112);
    s.execute_batch("CREATE TRIGGER dbo.t2 ON dbo.n INSTEAD OF INSERT AS RETURN").unwrap();
    assert_eq!(error(&mut s, "ALTER VIEW dbo.n AS SELECT id FROM dbo.b WHERE id > 0 WITH CHECK OPTION"), 4510);
}

#[test]
fn case_nests_to_level_10() {
    let mut s = session();
    let case = |n: usize| format!("SELECT {}1{}", "CASE WHEN 1 = 1 THEN ".repeat(n), " END".repeat(n));
    assert_eq!(rows(&mut s, &case(10)), "1");
    assert_eq!(error(&mut s, &case(11)), 125);
    for (open, close) in [("IIF(1 = 1, ", ", 0)"), ("COALESCE(NULL, ", ")"), ("NULLIF(", ", 2)"), ("CHOOSE(1, ", ")")] {
        assert_eq!(error(&mut s, &format!("SELECT {}1{}", open.repeat(11), close.repeat(11))), 125, "{open}");
    }
    assert_eq!(rows(&mut s, &format!("SELECT {}1{}", "ISNULL(NULL, ".repeat(11), ")".repeat(11))), "1");
}

/// One statement must never end the process for all other sessions.
#[test]
fn long_and_deep_statements_do_not_end_the_process() {
    stack::spawn(|| {
        let mut s = session();
        let join = |n: usize, separator: &str, term: &dyn Fn(usize) -> String| (0..n).map(term).collect::<Vec<_>>().join(separator);
        assert_eq!(rows(&mut s, &format!("SELECT COUNT(*) FROM (VALUES (1),(2),(9999)) t(x) WHERE {}", join(5000, " OR ", &|i| format!("x = {i}")))), "2");
        s.execute_batch("CREATE TABLE dbo.x(x int); INSERT dbo.x VALUES (1),(2),(9999)").unwrap();
        assert_eq!(rows(&mut s, &format!("SELECT COUNT(*) FROM dbo.x WHERE {}", join(5000, " AND ", &|i| format!("x <> {i}")))), "1");
        assert_eq!(rows(&mut s, &format!("CREATE TABLE #u(a int); INSERT #u {}; SELECT COUNT(*), SUM(a) FROM #u",
            join(1201, " UNION ALL ", &|i| format!("SELECT {i}")))), "1201 720600");
        for (sql, numbers) in [
            (format!("SELECT {}1{}", "(".repeat(50_000), ")".repeat(50_000)), [191, 191]),
            (format!("SELECT {}1", "- ".repeat(50_000)), [191, 191]),
            (format!("SELECT {}", join(20_000, "+", &|_| "1".into())), [8631, 8631]),
            (format!("{}SELECT 1;{}", "BEGIN ".repeat(50_000), " END".repeat(50_000)), [191, 191]),
        ] {
            assert!(numbers.contains(&error(&mut s, &sql)), "{}", &sql[..60]);
        }
        assert_eq!(rows(&mut s, "SELECT 1"), "1");
    }).unwrap().join().unwrap();
}
