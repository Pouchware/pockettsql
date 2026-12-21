//! Run with cargo run --release -p pockettsql-engine --example bulk_measure.
//! Median microseconds per 5,000-row in-memory bulk request after one warmup.
//! Includes INSERT BULK negotiation, excludes construction of the wire values.
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::SqlValue;
use std::time::Instant;

fn main() {
    for (label, ddl) in [
        ("heap", "id INT, label NVARCHAR(40)"),
        ("key", "id INT PRIMARY KEY, label NVARCHAR(40)"),
        (
            "identity",
            "seq INT IDENTITY PRIMARY KEY, id INT, label NVARCHAR(40)",
        ),
        (
            "indexed_identity",
            "seq INT IDENTITY PRIMARY KEY, id INT UNIQUE, label NVARCHAR(40)",
        ),
    ] {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(&format!("CREATE TABLE T({ddl})")).unwrap();
        let cols = ["id".into(), "label".into()];
        let mut times = Vec::new();
        for block in 0..11 {
            let data = (0..5000)
                .map(|n| {
                    vec![
                        SqlValue::Int(block * 5000 + n),
                        SqlValue::String("test".to_owned()),
                    ]
                })
                .collect();
            let start = Instant::now();
            s.execute_batch("INSERT BULK T(id INT, label NVARCHAR(40))")
                .unwrap();
            assert_eq!(s.execute_bulk_rows(&cols, data).unwrap(), 5000);
            times.push(start.elapsed().as_micros());
        }
        times.remove(0);
        times.sort();
        println!("{} {}", label, (times[4] + times[5]) / 2);
    }
}
