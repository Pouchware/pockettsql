//! Independent bag model for flat T-SQL compound queries. Reduce adjacent
//! intersections first, then apply UNION / EXCEPT to the resulting bags.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

type Bag = [usize; 5]; // NULL and the integers 1 through 4
const OPS: [&str; 4] = ["UNION ALL", "UNION", "EXCEPT", "INTERSECT"];

fn expected(terms: &[(usize, usize)]) -> Bag {
    let mut groups = Vec::<(usize, Bag)>::new();
    for &(op, v) in terms {
        if op == 3
            && let Some((_, prev)) = groups.last_mut()
        {
            let common = prev[v] > 0;
            *prev = [0; 5];
            prev[v] = usize::from(common);
        } else {
            let mut singleton = [0; 5];
            singleton[v] = 1;
            groups.push((op, singleton));
        }
    }
    let mut result = groups[0].1;
    for &(op, bag) in &groups[1..] {
        for (n, m) in result.iter_mut().zip(bag) {
            *n = match op {
                0 => *n + m,
                1 => usize::from(*n + m > 0),
                2 => usize::from(*n > 0 && m == 0),
                _ => unreachable!(),
            }
        }
    }
    result
}

fn sql(terms: &[(usize, usize)]) -> String {
    let mut q = String::new();
    for (i, &(op, v)) in terms.iter().enumerate() {
        if i > 0 {
            q.push_str(&format!(" {} ", OPS[op]));
        }
        let value = if v == 0 {
            "CAST(NULL AS INT)".into()
        } else {
            v.to_string()
        };
        q.push_str(&format!("SELECT {value} AS k"));
    }
    q
}

fn check(session: &mut Session, terms: &[(usize, usize)]) -> Result<(), String> {
    let out = session
        .execute_batch(&sql(terms))
        .map_err(|e| format!("{e:?}"))?;
    let mut sets = out.into_iter().filter_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r),
        _ => None,
    });
    let rs = sets.next().ok_or("missing result")?;
    if sets.next().is_some() || rs.columns.len() != 1 || rs.columns[0].name != "k" {
        return Err(format!("unexpected result shape {:?}", rs.columns));
    }
    let mut actual = [0; 5];
    for row in rs.rows {
        let v = match row.as_slice() {
            [SqlValue::Null] => 0,
            [SqlValue::Int(n @ 1..=4)] => usize::try_from(*n).unwrap(),
            _ => return Err(format!("unexpected row {row:?}")),
        };
        actual[v] += 1;
    }
    let want = expected(terms);
    if want != actual {
        return Err(format!("expected {want:?}, got {actual:?}"));
    }
    Ok(())
}

#[test]
fn mixed_set_operators_preserve_bags() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for seed in [1973_u64, 5399, 8117] {
        let mut state = seed;
        let mut draw = |bound: usize| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            usize::try_from(state >> 32).unwrap() % bound
        };
        for trial in 0..128 {
            let mut terms: Vec<_> = (0..3 + draw(10)).map(|_| (draw(4), draw(5))).collect();
            if check(&mut s, &terms).is_err() {
                let mut i = 0;
                while terms.len() > 1 && i < terms.len() {
                    let mut smaller = terms.clone();
                    smaller.remove(i);
                    if check(&mut s, &smaller).is_err() {
                        terms = smaller;
                        i = 0;
                    } else {
                        i += 1;
                    }
                }
                panic!(
                    "seed={seed} trial={trial} reduced={} error={:?}",
                    sql(&terms),
                    check(&mut s, &terms)
                );
            }
        }
    }
}
