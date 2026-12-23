//! GROUP BY ALL keeps the groups that WHERE leaves empty.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn session() -> Session {
    let mut session = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    session.execute_batch("CREATE TABLE dbo.t(k int, v int); INSERT dbo.t VALUES (1, 5), (1, 7), (2, 1), (2, 2), (2, 3), (3, 9)").unwrap();
    session
}

fn rows(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let sets = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    sets.flatten().map(|row| row.iter().map(SqlValue::to_display_string).collect::<Vec<_>>().join(" ")).collect()
}

#[test]
fn only_aggregates_see_the_condition() {
    let mut s = session();
    assert_eq!(rows(&mut s, "SELECT k, COUNT(*), SUM(v), COUNT(DISTINCT v) FROM dbo.t WHERE v > 4 GROUP BY ALL k ORDER BY k"),
        ["1 2 12 2", "2 0 NULL 0", "3 1 9 1"]);
    assert_eq!(rows(&mut s, "SELECT k FROM dbo.t WHERE v > 4 GROUP BY ALL k HAVING COUNT(*) = 0"), ["2"]);
    assert_eq!(rows(&mut s, "SELECT x.c FROM (SELECT COUNT(*) AS c FROM dbo.t WHERE v > 100 GROUP BY ALL k) x"), ["0", "0", "0"]);
}

#[test]
fn order_by_uses_the_same_aggregates() {
    let mut s = session();
    // Without the condition the group 2 is the largest.
    assert_eq!(rows(&mut s, "SELECT k FROM dbo.t WHERE v > 4 GROUP BY ALL k ORDER BY COUNT(*) DESC, k"), ["1", "3", "2"]);
}

#[test]
fn the_condition_can_contain_a_subquery() {
    let mut s = session();
    assert_eq!(rows(&mut s, "SELECT k, SUM(v) FROM dbo.t o WHERE v = (SELECT MAX(i.v) FROM dbo.t i WHERE i.k = o.k) AND k < 3
        GROUP BY ALL k ORDER BY k"), ["1 7", "2 3", "3 NULL"]);
    assert_eq!(s.execute_batch("SELECT SUM((SELECT 1)) FROM dbo.t").unwrap_err().number, 130);
}

#[test]
fn grouping_sets_are_refused() {
    let mut s = session();
    for clause in ["k WITH ROLLUP", "ROLLUP(k)", "GROUPING SETS((k), ())"] {
        assert_eq!(s.execute_batch(&format!("SELECT k FROM dbo.t GROUP BY ALL {clause}")).unwrap_err().number, 1028, "{clause}");
    }
}
