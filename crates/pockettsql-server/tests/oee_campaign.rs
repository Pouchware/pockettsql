//! Independent local model. Occupancy is a per-second bitmap, not a second
//! implementation of the SQL window/interval algorithm.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

const REPORT: &str = include_str!("corpus/workloads/oee.sql");
const SHIFT: i32 = 3600;

#[derive(Clone, Copy, Debug)]
struct Stop(i32, Option<i32>);

fn timestamp(seconds: i32) -> String {
    let t = seconds + 3600;
    format!(
        "'2025-04-01T{:02}:{:02}:{:02}'",
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

fn input(stops: &[Stop]) -> String {
    let mut sql = String::from("DELETE FROM Stops;");
    if !stops.is_empty() {
        sql.push_str("INSERT Stops VALUES ");
        for (i, Stop(start, end)) in stops.iter().enumerate() {
            if i > 0 {
                sql.push(',');
            }
            sql.push_str(&format!(
                "({i},42,{},{})",
                timestamp(*start),
                end.map(timestamp).unwrap_or_else(|| "NULL".to_owned())
            ));
        }
    }
    sql
}

fn ratio(n: i64, d: i64) -> Option<String> {
    if d == 0 {
        return None;
    }
    let scaled = (n * 1_000_000 + d / 2) / d;
    Some(format!("{}.{:06}", scaled / 1_000_000, scaled % 1_000_000))
}

fn check(s: &mut Session, stops: &[Stop]) -> Result<(), String> {
    let mut occupied = [false; SHIFT as usize];
    for Stop(a, b) in stops {
        let lo = (*a).clamp(0, SHIFT) as usize;
        let hi = b.unwrap_or(SHIFT).clamp(0, SHIFT) as usize;
        occupied[lo..hi].fill(true);
    }
    let down = occupied.iter().filter(|x| **x).count() as i64;
    let planned = i64::from(SHIFT);
    let run = planned - down;
    let expected = vec![
        Some("1".into()),
        Some(planned.to_string()),
        Some(down.to_string()),
        Some(run.to_string()),
        ratio(run, planned),
        ratio(1200, run),
        ratio(19, 20),
        ratio(1140, planned),
    ];
    s.execute_batch(&input(stops))
        .map_err(|e| format!("setup: {e:?}"))?;
    let result = s
        .execute_batch(REPORT)
        .map_err(|e| format!("query: {e:?}"))?;
    let sets: Vec<_> = result
        .iter()
        .filter_map(|o| {
            if let ExecOutput::ResultSet(r) = o {
                Some(r)
            } else {
                None
            }
        })
        .collect();
    if sets.len() != 1 || sets[0].rows.len() != 1 {
        return Err(format!("unexpected shape {sets:?}"));
    }
    let actual = sets[0].rows[0]
        .iter()
        .map(|v| match v {
            SqlValue::Null => None,
            SqlValue::Int(i) => Some(i.to_string()),
            SqlValue::Decimal(d) => Some(d.to_string()),
            other => Some(format!("unexpected {other:?}")),
        })
        .collect::<Vec<_>>();
    if actual != expected {
        return Err(format!("expected {expected:?}, got {actual:?}"));
    }
    // The fixed shift always has a quality issue. Its second reason applies
    // once if any second was occupied, regardless of duplicates and overlap.
    let review = s
        .execute_batch(include_str!("corpus/workloads/shift_review.sql"))
        .map_err(|e| format!("review: {e:?}"))?;
    let sets: Vec<_> = review
        .into_iter()
        .filter_map(|out| match out {
            ExecOutput::ResultSet(rs) => Some(rs.rows),
            _ => None,
        })
        .collect();
    let reasons = SqlValue::Int(1 + i32::from(down > 0));
    let expected = vec![
        vec![vec![SqlValue::Int(1), reasons.clone(), reasons]],
        vec![],
    ];
    if sets != expected {
        return Err(format!("review expected {expected:?}, got {sets:?}"));
    }
    Ok(())
}

#[test]
fn shift_occupancy_matches_second_bitmap() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(include_str!("corpus/workloads/oee_setup.sql"))
        .unwrap();
    s.execute_batch("DELETE FROM ShiftPlan; INSERT ShiftPlan VALUES (1,42,'2025-04-01T01:00:00','2025-04-01T02:00:00',60,20,19)").unwrap();
    for seed in [11_u64, 2022, 2025] {
        let mut state = seed;
        let mut random = |limit: u64| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 32) % limit) as i32
        };
        for trial in 0..48 {
            let mut stops = Vec::new();
            for _ in 0..random(16) {
                let a = random(4200) - 300;
                let b = if random(13) == 0 {
                    None
                } else {
                    Some(a + 1 + random(900))
                };
                stops.push(Stop(a, b));
            }
            if trial == 0 {
                stops = vec![Stop(-1, None)]
            }
            for pass in 0..2 {
                if pass == 1 {
                    stops.reverse();
                    if let Some(first) = stops.first().copied() {
                        stops.push(first);
                    }
                }
                if let Err(cause) = check(&mut s, &stops) {
                    let mut idx = 0;
                    while idx < stops.len() {
                        let mut candidate = stops.clone();
                        candidate.remove(idx);
                        if check(&mut s, &candidate).is_err() {
                            stops = candidate;
                            idx = 0;
                        } else {
                            idx += 1;
                        }
                    }
                    panic!(
                        "seed {seed} trial {trial} pass {pass}: {cause}\nReduced input: {}",
                        input(&stops)
                    );
                }
            }
        }
    }
}
