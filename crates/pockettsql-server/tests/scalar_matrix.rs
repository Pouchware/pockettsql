// Deterministic expectations from integer arithmetic and SQL storage widths.
// These checks complement the live-server oracle, not a second SQL dialect.
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::ExecOutput;

fn check(cases: Vec<(String, String)>) {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let mut failures = vec![];
    for chunk in cases.chunks(25) {
        let sql = format!(
            "SELECT {}",
            chunk
                .iter()
                .map(|c| c.0.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let outputs = session
            .execute_batch(&sql)
            .unwrap_or_else(|e| panic!("{}: {e:?}", chunk[0].0));
        let row = outputs
            .iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => rs.rows.first(),
                _ => None,
            })
            .unwrap();
        assert_eq!(chunk.len(), row.len());
        for ((expr, expected), actual) in chunk.iter().zip(row) {
            let value = actual.to_display_string();
            if value != *expected {
                failures.push(format!("{expr}: expected {expected}, got {value}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} failed: {:?}",
        failures.len(),
        cases.len(),
        &failures[..failures.len().min(5)]
    );
}

#[test]
fn datetime_millisecond_ticks() {
    // DATETIME has 300 ticks per second. Round to a tick, then back to milliseconds.
    check((0..1000).map(|ms| {
        let ticks = (ms * 300 + 500) / 1000;
        let rounded = (ticks * 1000 + 150) / 300;
        (format!("DATEDIFF(ms, CAST('20240101' AS DATETIME), CAST('2024-01-01T00:00:00.{ms:03}' AS DATETIME))"), rounded.to_string())
    }).collect());
}

#[test]
fn fixed_storage_lengths() {
    let mut cases = vec![];
    for p in 1..=38 {
        for s in [0, p] {
            let width = match p {
                1..=9 => 5,
                10..=19 => 9,
                20..=28 => 13,
                _ => 17,
            };
            cases.push((
                format!("DATALENGTH(CAST(0 AS DECIMAL({p},{s})))"),
                width.to_string(),
            ));
        }
    }
    for s in 0..=7 {
        let time = match s {
            0..=2 => 3,
            3..=4 => 4,
            _ => 5,
        };
        for (ty, extra) in [("TIME", 0), ("DATETIME2", 3), ("DATETIMEOFFSET", 5)] {
            cases.push((
                format!("DATALENGTH(CAST('2024-01-01T12:34:56' AS {ty}({s})))"),
                (time + extra).to_string(),
            ));
        }
    }
    check(cases);
}

#[test]
fn binary_integer_widths() {
    let mut cases = vec![];
    for n in [
        -2147483647_i32,
        -65536,
        -32769,
        -32768,
        -256,
        -1,
        0,
        1,
        255,
        256,
        32767,
        32768,
        65535,
        2147483647,
    ] {
        for (width, ty, expected) in [
            (1, "TINYINT", i32::from(n as u8)),
            (2, "SMALLINT", i32::from(n as i16)),
            (4, "INT", n),
        ] {
            cases.push((
                format!("CAST(CAST(CAST({n} AS INT) AS BINARY({width})) AS {ty})"),
                expected.to_string(),
            ));
        }
    }
    check(cases);
}

#[test]
fn integer_average_truncates_toward_zero() {
    let mut cases = vec![];
    for a in [-99999, -13, -1, 0, 1, 13, 99999] {
        for b in [-100, -3, -1, 0, 1, 3, 100] {
            cases.push((
                format!("(SELECT AVG(v) FROM (VALUES ({a}), (NULL), ({b})) t(v))"),
                ((a + b) / 2).to_string(),
            ));
        }
    }
    check(cases);
}

#[test]
fn integer_character_comparison_keys() {
    let mut cases = Vec::new();
    for a in [-100, -12, -1, 0, 1, 2, 11, 100] {
        for b in [-100, -12, -1, 0, 1, 2, 11, 100] {
            let literal = format!("'{a:05}'");
            let equal = i32::from(a == b).to_string();
            for predicate in [
                format!("{literal} IN ({b}, NULL)"),
                format!("{b} IN ({literal})"),
                format!("{literal} BETWEEN {b} AND {b}"),
                format!("NULLIF({literal},{b}) IS NULL"),
                format!("{b} IN (SELECT {literal})"),
            ] {
                cases.push((
                    format!("CASE WHEN {predicate} THEN 1 ELSE 0 END"),
                    equal.clone(),
                ));
            }
            cases.push((format!("CASE {literal} WHEN {b} THEN 1 ELSE 0 END"), equal));
        }
    }
    check(cases);
}

#[test]
fn substring_boundaries() {
    let mut cases = Vec::new();
    for start in -4..=9 {
        for len in 0..=10 {
            let expected = "abcdef"
                .chars()
                .enumerate()
                .filter(|(idx, _)| (start..start + len).contains(&(*idx as i32 + 1)))
                .map(|(_, c)| c)
                .collect();
            cases.push((format!("SUBSTRING('abcdef',{start},{len})"), expected));
        }
    }
    check(cases);
}

#[test]
fn aggregate_types_survive_empty_inputs() {
    use pockettsql_types::{SqlType, SqlValue};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let outputs = session.execute_batch(
        "CREATE TABLE EmptyAgg(t TINYINT, s SMALLINT, b BIGINT, d DECIMAL(12,2), h DECIMAL(18,9));
         SELECT SUM(t), AVG(s), AVG(b), SUM(d), AVG(d), AVG(h) FROM EmptyAgg",
    ).unwrap();
    let rs = outputs
        .iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .unwrap();
    let decimal = |scale| SqlType::Decimal {
        precision: 38,
        scale,
    };
    assert_eq!(
        rs.columns
            .iter()
            .map(|c| c.sql_type.clone())
            .collect::<Vec<_>>(),
        [
            SqlType::Int,
            SqlType::Int,
            SqlType::BigInt,
            decimal(2),
            decimal(6),
            decimal(9)
        ]
    );
    assert_eq!(rs.rows, vec![vec![SqlValue::Null; 6]]);
}

#[test]
fn every_tinyint_promotes_and_complements_at_the_right_width() {
    let mut cases = vec![];
    for n in 0..=255 {
        let value = format!("CAST({n} AS TINYINT)");
        for (expr, expected) in [
            (format!("-{value}"), -n),
            (format!("~{value} + 0"), 255 - n),
            (format!("ROUND({value},-1)"), ((n + 5) / 10) * 10),
            (format!("POWER({value},2)"), n * n),
        ] {
            cases.push((expr, expected.to_string()));
        }
    }
    check(cases);
}

#[test]
fn round_exact_extreme_lengths() {
    let mut cases = vec![];
    for n in [-125, -101, -50, -1, 0, 1, 50, 101, 125] {
        for digits in [-1000, -39, -38, -20, -5, -2, -1, 0, 1, 2, 3, 255, 256, 1024] {
            for truncate in [0, 1] {
                let factor = 10_i32.pow((2_i32 - digits).clamp(0, 5) as u32);
                let rounded = if truncate == 1 {
                    n / factor * factor
                } else {
                    ((n as f64 / factor as f64).round() as i32) * factor
                };
                cases.push((
                    format!(
                        "ROUND(CAST({:.2} AS DECIMAL(12,2)),{digits},{truncate})",
                        n as f64 / 100.0
                    ),
                    format!("{:.2}", rounded as f64 / 100.0),
                ));
            }
        }
    }
    check(cases);
}
