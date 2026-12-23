//! The rows that TOP, SET ROWCOUNT and a cursor take without ORDER BY, as
//! measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn numbers(s: &mut Session, sql: &str) -> Vec<i32> {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    out.into_iter().flat_map(|o| match o { ExecOutput::ResultSet(r) => r.rows, _ => Vec::new() })
        .map(|row| match row[0] { SqlValue::Int(n) => n, ref other => panic!("{sql}: {other:?}") }).collect()
}

/// Run each statement on new rows, in a temporary and in a stored table.
fn check(columns: &str, cases: &[(&str, &[i32])]) {
    for table in ["#w", "dbo.w"] {
        for (sql, expected) in cases {
            let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
            s.execute_batch(&format!("CREATE TABLE {table}({columns})")).unwrap();
            s.execute_batch(&format!("INSERT {table}(id, p) VALUES (2, 1), (50, 2), (3, 3), (7, 0)")).unwrap();
            let sql = sql.replace("{t}", table);
            assert_eq!(numbers(&mut s, &sql), *expected, "{columns}: {sql}");
        }
    }
}

const DELETE: &str = "DELETE TOP (1) {t} OUTPUT deleted.id";
const LIMITED: &str = "SET ROWCOUNT 1; DELETE {t} OUTPUT deleted.id; SET ROWCOUNT 0";
const UPDATE: &str = "UPDATE TOP (2) {t} SET id = id + 100; SELECT id FROM {t} ORDER BY id";
const READ: &str = "SELECT id FROM {t}";
const CURSOR: &str = "DECLARE c CURSOR FOR SELECT id FROM {t}; OPEN c; FETCH c; FETCH c; CLOSE c; DEALLOCATE c";

#[test]
fn a_descending_key_gives_its_order() {
    check("id int, p int, PRIMARY KEY (id DESC)", &[
        (DELETE, &[50]), (LIMITED, &[50]), (UPDATE, &[2, 3, 107, 150]), (READ, &[50, 7, 3, 2]), (CURSOR, &[50, 7]),
    ]);
    check("id int, p int, k int DEFAULT 1, PRIMARY KEY (p DESC, id)", &[
        (DELETE, &[3]), (LIMITED, &[3]), (UPDATE, &[2, 7, 103, 150]), (CURSOR, &[3, 50]),
    ]);
}

#[test]
fn a_clustered_index_gives_its_order() {
    check("id int, p int, INDEX cx CLUSTERED (p)", &[
        (DELETE, &[7]), (UPDATE, &[3, 50, 102, 107]), (READ, &[7, 2, 50, 3]), (CURSOR, &[7, 2]),
    ]);
}

#[test]
fn a_write_follows_the_narrowest_index() {
    check("id int PRIMARY KEY, p int, INDEX nx (p)", &[
        (DELETE, &[7]), (UPDATE, &[3, 50, 102, 107]), (READ, &[7, 2, 50, 3]),
        ("UPDATE TOP (1) {t} SET p = p + 9 OUTPUT deleted.id", &[7]),
        ("DECLARE @n int = 1; UPDATE TOP (@n) {t} SET p = p + 9 OUTPUT deleted.id", &[2]),
        ("UPDATE TOP (25) PERCENT {t} SET p = p + 9 OUTPUT deleted.id", &[7]),
        ("SET ROWCOUNT 1; UPDATE {t} SET p = p + 9 OUTPUT deleted.id; SET ROWCOUNT 0", &[2]),
        ("DELETE TOP (1) {t} OUTPUT deleted.id WHERE id > 2", &[3]),
    ]);
    // The index does not hold the whole row that a new clustered key moves.
    check("id int PRIMARY KEY, p int, q int DEFAULT 0, INDEX nx (p)", &[
        (UPDATE, &[7, 50, 102, 103]), ("UPDATE TOP (1) {t} SET id = id + 100 OUTPUT deleted.id", &[7]),
        ("DECLARE @n int = 1; UPDATE TOP (@n) {t} SET q = 1 OUTPUT deleted.id", &[7]),
    ]);
    check("id int PRIMARY KEY NONCLUSTERED, p int, INDEX cx CLUSTERED (p DESC)", &[
        (DELETE, &[2]), (UPDATE, &[2, 7, 103, 150]), ("UPDATE TOP (1) {t} SET id = 9 OUTPUT deleted.id", &[2]),
    ]);
}
