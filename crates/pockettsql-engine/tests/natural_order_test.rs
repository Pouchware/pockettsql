//! The order of rows without ORDER BY, as SQL Server 2022 returns small tables.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session(setup: &str) -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    s.execute_batch(setup).unwrap();
    s
}

fn rows(s: &mut Session, sql: &str) -> String {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let set = out.iter().rev().find_map(|o| match o {
        ExecOutput::ResultSet(set) => Some(set),
        _ => None,
    }).unwrap();
    set.rows.iter().map(|r| r.iter().map(|v| v.to_display_string()).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("|")
}

fn check(s: &mut Session, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(rows(s, sql), *expected, "{sql}");
    }
}

#[test]
fn a_scan_follows_the_clustered_index() {
    let mut s = session("CREATE TABLE dbo.c(id int PRIMARY KEY, v int, s varchar(9));
        INSERT dbo.c VALUES (3,1,'c'),(1,3,'a'),(2,2,'b'),(5,5,'e'),(4,4,'d');
        CREATE TABLE dbo.k(a int, b int, PRIMARY KEY (b DESC, a)); INSERT dbo.k VALUES (1,1),(2,2),(1,2),(3,3);");
    s.execute_batch("CREATE VIEW dbo.vc AS SELECT id, v FROM dbo.c").unwrap();
    check(&mut s, &[
        ("SELECT v FROM dbo.c", "3|2|1|4|5"),
        ("SELECT TOP 2 * FROM dbo.c", "1 3 a|2 2 b"),
        ("SELECT TOP 2 * FROM dbo.vc", "1 3|2 2"),
        ("WITH q AS (SELECT * FROM dbo.c) SELECT TOP 2 * FROM q", "1 3 a|2 2 b"),
        ("SELECT * FROM dbo.k", "3 3|1 2|2 2|1 1"),
        ("SELECT STRING_AGG(s, ',') FROM dbo.c", "a,b,c,d,e"),
        ("DECLARE @s varchar(50) = ''; SELECT @s += s FROM dbo.c; SELECT @s", "abcde"),
        ("DECLARE @t TABLE(id int PRIMARY KEY, v int); INSERT @t VALUES (3,1),(1,2),(2,3); SELECT TOP 1 v FROM @t", "2"),
        // The narrow index holds both columns.
        ("CREATE INDEX iv ON dbo.c(v); SELECT id, v FROM dbo.c", "3 1|2 2|1 3|4 4|5 5"),
        ("SELECT s FROM dbo.c", "a|b|c|d|e"),
    ]);
}

#[test]
fn windows_and_groups_leave_their_rows_sorted() {
    let mut s = session("CREATE TABLE dbo.g(id int PRIMARY KEY, a int, b varchar(9));
        INSERT dbo.g VALUES (1,3,'x'),(2,1,'b'),(3,2,'a'),(4,3,'d'),(5,1,'c'),(6,2,'a')");
    check(&mut s, &[
        ("SELECT TOP 3 id, ROW_NUMBER() OVER (ORDER BY a DESC, id) FROM dbo.g", "1 1|4 2|3 3"),
        ("SELECT id, ROW_NUMBER() OVER (PARTITION BY a ORDER BY id DESC) FROM dbo.g", "5 1|2 2|6 1|3 2|4 1|1 2"),
        ("SELECT id, NTILE(2) OVER w FROM dbo.g WINDOW w AS (ORDER BY b, id)", "3 1|6 1|2 1|5 2|4 2|1 2"),
        ("SELECT id, a AS b, ROW_NUMBER() OVER (ORDER BY b, id) FROM dbo.g", "3 2 1|6 2 2|2 1 3|5 1 4|4 3 5|1 3 6"),
        ("SELECT id, ROW_NUMBER() OVER (ORDER BY (SELECT 1)) FROM dbo.g", "1 1|2 2|3 3|4 4|5 5|6 6"),
        ("SELECT DISTINCT b, a FROM dbo.g", "a 2|b 1|c 1|d 3|x 3"),
        ("SELECT DISTINCT TOP 2 a FROM dbo.g", "1|2"),
        ("SELECT a, b, SUM(id) FROM dbo.g GROUP BY a, b", "2 a 9|1 b 2|1 c 5|3 d 4|3 x 1"),
        ("SELECT a, b FROM dbo.g GROUP BY a, b", "1 b|1 c|2 a|3 d|3 x"),
        ("SELECT a, b, SUM(id) FROM dbo.g GROUP BY ROLLUP(a, b)",
            "1 b 2|1 c 5|1 NULL 7|2 a 9|2 NULL 9|3 d 4|3 x 1|3 NULL 5|NULL NULL 21"),
    ]);
}
