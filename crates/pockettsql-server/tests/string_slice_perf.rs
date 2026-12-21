use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlValue};
use std::time::Instant;

#[test]
#[ignore = "manual timing comparison"]
fn substring_projection() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session
        .execute_batch(
            "CREATE TABLE SliceInput(id INT PRIMARY KEY, v NVARCHAR(512));
        INSERT SliceInput VALUES(1,REPLICATE(N'abcdefgh',64))",
        )
        .unwrap();
    for i in 0..13 {
        session
            .execute_batch(&format!(
                "INSERT SliceInput SELECT id+{},v FROM SliceInput",
                1 << i
            ))
            .unwrap();
    }
    for source in [
        "SliceInput a",
        "SliceInput a JOIN SliceInput b ON a.id=b.id",
    ] {
        let sql = format!("SELECT SUBSTRING(a.v,3,4) FROM {source}");
        let mut timings = Vec::new();
        for i in 0..12 {
            let start = Instant::now();
            let output = session.execute_batch(&sql).unwrap();
            let elapsed = start.elapsed().as_micros();
            let rows = output
                .iter()
                .find_map(|v| match v {
                    ExecOutput::ResultSet(rs) => Some(&rs.rows),
                    _ => None,
                })
                .unwrap();
            assert_eq!(rows.len(), 8192);
            assert!(
                rows.iter()
                    .all(|r| matches!(&r[0], SqlValue::String(s) if s == "cdef"))
            );
            if i > 0 {
                timings.push(elapsed);
            }
        }
        timings.sort_unstable();
        println!("{source} median {} us", timings[5]);
    }
}
