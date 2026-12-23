//! Message 8153, measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    for sql in ["CREATE TABLE dbo.nx(g int NOT NULL, a int, s varchar(5), i int)", "CREATE INDEX ix ON dbo.nx(i)",
        "INSERT dbo.nx VALUES (1, 1, 'a', 1), (1, NULL, NULL, NULL), (2, 3, 'c', 3)",
        "CREATE FUNCTION dbo.nf() RETURNS int AS BEGIN RETURN (SELECT SUM(a) FROM dbo.nx) END"]
    {
        s.execute_batch(sql).unwrap();
    }
    s
}

/// One letter for each output: S result set, N the warning, C a row count.
fn shape(s: &mut Session, sql: &str) -> String {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(_) => Some('S'),
        ExecOutput::RowCount { .. } => Some('C'),
        ExecOutput::Message(m) if m.number == 8153 => Some('N'),
        _ => None,
    }).collect()
}

#[test]
fn the_warning_follows_the_rows() {
    let mut s = session();
    for sql in ["SELECT SUM(a), COUNT(a) FROM dbo.nx", "SELECT COUNT(DISTINCT s) FROM dbo.nx", "SELECT MAX(s) FROM dbo.nx",
        "SELECT g, AVG(a) FROM dbo.nx GROUP BY g", "SELECT STDEV(a) FROM dbo.nx", "SELECT SUM(a) OVER () FROM dbo.nx",
        "SELECT dbo.nf()", "SELECT MAX(i) FROM dbo.nx GROUP BY g", "SELECT (SELECT SUM(a) FROM dbo.nx)"]
    {
        assert_eq!(shape(&mut s, sql), "SNC", "{sql}");
    }
}

#[test]
fn no_warning_without_a_null() {
    let mut s = session();
    for sql in ["SELECT COUNT(*) FROM dbo.nx", "SELECT SUM(g) FROM dbo.nx", "SELECT SUM(a) FROM dbo.nx WHERE a IS NOT NULL",
        "SELECT SUM(a) FROM dbo.nx WHERE 1 = 0", "SELECT STRING_AGG(s, ',') FROM dbo.nx", "SELECT MAX(i) FROM dbo.nx",
        "SELECT * FROM (SELECT g, a FROM dbo.nx) p PIVOT (SUM(a) FOR g IN ([1], [2])) q"]
    {
        assert_eq!(shape(&mut s, sql), "SC", "{sql}");
    }
    assert_eq!(shape(&mut s, "SET ANSI_WARNINGS OFF; SELECT SUM(a) FROM dbo.nx; SET ANSI_WARNINGS ON"), "SC");
}

#[test]
fn other_statements() {
    let mut s = session();
    for (sql, expected) in [
        ("IF (SELECT SUM(a) FROM dbo.nx) > 0 SELECT 1", "NSC"),
        ("DECLARE @x int = (SELECT SUM(a) FROM dbo.nx); SELECT @x", "NSC"),
        ("SELECT SUM(a) FROM dbo.nx; SELECT MAX(a) FROM dbo.nx", "SNCSNC"),
        ("INSERT dbo.nx(g, a) SELECT 9, SUM(a) FROM dbo.nx", "NC"),
        ("UPDATE dbo.nx SET a = (SELECT MAX(a) FROM dbo.nx) WHERE g = 9", "NC"),
        ("DELETE dbo.nx WHERE g = 9", "C"),
    ] {
        assert_eq!(shape(&mut s, sql), expected, "{sql}");
    }
    let error = s.execute_batch("SELECT SUM(a) / 0 FROM dbo.nx").expect_err("division");
    assert_eq!((error.number, error.trailing_info.map(|e| e.number)), (8134, Some(8153)));
}

/// A wrapped column must still compare by its own collation.
#[test]
fn the_collation_of_a_column_stays() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.nc(b varchar(5) COLLATE Latin1_General_BIN2, c varchar(5))").unwrap();
    s.execute_batch("INSERT dbo.nc VALUES ('a', 'a'), ('B', 'B'), ('A', 'A'), (NULL, NULL)").unwrap();
    let out = s.execute_batch("SELECT MAX(b), MAX(c), COUNT(DISTINCT b), COUNT(DISTINCT c) FROM dbo.nc").unwrap();
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!("no rows") };
    let row: Vec<_> = set.rows[0].iter().map(pockettsql_types::SqlValue::to_display_string).collect();
    assert_eq!(row, ["a", "B", "3", "2"]);
}
