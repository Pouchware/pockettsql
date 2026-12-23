use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlType, SqlValue};

fn query(sql: &str) -> pockettsql_types::ResultSet {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE production(plant INT NOT NULL, line INT, qty INT);
    INSERT production VALUES (1,2,10),(1,2,20),(1,NULL,5),(2,3,7)",
    )
    .unwrap();
    let out = s
        .execute_batch(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let ExecOutput::ResultSet(rs) = out.into_iter().next().unwrap() else {
        panic!()
    };
    rs
}

#[test]
fn cube_preserves_input_rows_distinguishes_real_nulls_and_orders_bits() {
    use SqlValue::{Int as I, Null as N};
    let rs = query(
        "SELECT plant,line,GROUPING_ID(plant,line) AS mask,GROUPING_ID(line,plant) AS rev,
        COUNT(line) AS present,SUM(plant) AS plants,SUM(qty) AS units
        FROM production GROUP BY CUBE(plant,line) ORDER BY mask,plant,line",
    );
    assert_eq!(
        rs.rows,
        vec![
            vec![I(1), N, I(0), I(0), I(0), I(1), I(5)],
            vec![I(1), I(2), I(0), I(0), I(2), I(2), I(30)],
            vec![I(2), I(3), I(0), I(0), I(1), I(2), I(7)],
            vec![I(1), N, I(1), I(2), I(2), I(3), I(35)],
            vec![I(2), N, I(1), I(2), I(1), I(2), I(7)],
            vec![N, N, I(2), I(1), I(0), I(1), I(5)],
            vec![N, I(2), I(2), I(1), I(2), I(2), I(30)],
            vec![N, I(3), I(2), I(1), I(1), I(2), I(7)],
            vec![N, N, I(3), I(3), I(3), I(5), I(42)],
        ]
    );
    assert!(rs.columns[0].nullable);
    assert_eq!(rs.columns[2].sql_type, SqlType::Int);
}
#[test]
fn grand_total_is_a_single_group_even_without_visible_aggregates() {
    // SQL Server 2022 returns no total for grouping sets over no rows.
    let total = vec![SqlValue::Null, SqlValue::Int(1)];
    for (filter, expected) in [("", vec![total]), ("WHERE qty < 0", vec![])] {
        let rs = query(&format!(
            "SELECT plant, GROUPING_ID(plant) AS flag FROM production {filter} GROUP BY ROLLUP(plant) HAVING GROUPING(plant)=1"
        ));
        assert_eq!(rs.rows, expected, "{filter}");
    }
}
#[test]
fn grouping_expressions_are_scoped_and_checked_before_parameter_lowering() {
    let rs = query(
        "SELECT GROUPING_ID(plant+1) AS mask, SUM(plant+1) AS output_sum FROM production GROUP BY ROLLUP(plant+1) ORDER BY GROUPING_ID(plant+1), output_sum",
    );
    assert_eq!(
        rs.rows,
        vec![
            vec![SqlValue::Int(0), SqlValue::Int(3)],
            vec![SqlValue::Int(0), SqlValue::Int(6)],
            vec![SqlValue::Int(1), SqlValue::Int(9)]
        ]
    );
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE t(a INT,b INT)").unwrap();
    for (sql, num) in [
        ("SELECT GROUPING(a) FROM t", 8160),
        ("SELECT GROUPING_ID(a,b) FROM t GROUP BY ROLLUP(a)", 8161),
        (
            "SELECT (SELECT GROUPING(a)) FROM t GROUP BY ROLLUP(a)",
            8160,
        ),
    ] {
        assert_eq!(s.execute_batch(sql).unwrap_err().number, num, "{sql}");
    }
}

#[test]
fn cube_covers_every_mask_across_compound_query_boundaries() {
    for width in [7, 9, 12] {
        let keys = (1..=width)
            .map(|i| format!("k{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let vals = (1..=width)
            .map(|i| format!("{i} AS k{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let rs = query(&format!(
            "SELECT GROUPING_ID({keys}) AS mask,COUNT(*) AS n FROM (SELECT {vals}) t GROUP BY CUBE({keys}) ORDER BY mask"
        ));
        assert_eq!(rs.rows.len(), 1 << width);
        for (mask, row) in (0..).zip(&rs.rows) {
            assert_eq!(*row, vec![SqlValue::Int(mask), SqlValue::Int(1)]);
        }
    }
}

#[test]
fn grouping_products_keep_composite_keys_and_duplicate_groups() {
    use SqlValue::Int as I;
    let rs = query(
        "SELECT GROUPING_ID(plant,line,qty) AS mask, SUM(qty) AS total FROM production
        WHERE qty=7 GROUP BY CUBE((plant,line)), GROUPING SETS ((qty), (), ()) ORDER BY mask",
    );
    assert_eq!(rs.rows, [0, 1, 1, 6, 7, 7].map(|id| vec![I(id), I(7)]));
    let rs = query(
        "SELECT plant,GROUPING_ID(plant,line) AS mask,COUNT(line) AS n FROM production
        GROUP BY plant, ROLLUP(line) HAVING GROUPING(line)=1 ORDER BY plant",
    );
    assert_eq!(
        rs.rows,
        vec![vec![I(1), I(1), I(2)], vec![I(2), I(1), I(1)]]
    );
    let rs = query("SELECT COUNT(*) AS n FROM production WHERE qty=0 GROUP BY ()");
    assert!(rs.rows.is_empty());
}

#[test]
fn grouping_limits_are_enforced_before_expansion() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for (op, n, code) in [("CUBE", 13, 10703), ("ROLLUP", 33, 10706)] {
        let keys = vec!["i"; n].join(",");
        let sql = format!("SELECT COUNT(*) FROM (SELECT 1 AS i) d GROUP BY {op}({keys})");
        assert_eq!(s.execute_batch(&sql).unwrap_err().number, code);
    }
}

#[test]
fn grouping_limits_apply_to_the_complete_relation() {
    use SqlValue::{Int as I, Null as N};
    for top in ["TOP (2)", "TOP (50) PERCENT", "TOP (2) WITH TIES"] {
        let rs = query(&format!(
            "SELECT {top} plant, SUM(qty) AS units FROM production GROUP BY ROLLUP(plant) ORDER BY units DESC"
        ));
        assert_eq!(rs.rows, vec![vec![N, I(42)], vec![I(1), I(35)]], "{top}");
    }
    let rs =
        query("SELECT DISTINCT plant FROM production GROUP BY CUBE(plant,line) ORDER BY plant");
    assert_eq!(rs.rows, vec![vec![N], vec![I(1)], vec![I(2)]]);
    let rs = query(
        "SELECT DISTINCT TOP (50) PERCENT plant FROM production GROUP BY CUBE(plant,line) ORDER BY plant",
    );
    assert_eq!(rs.rows, vec![vec![N], vec![I(1)]]);
    let rs = query(
        "SELECT TOP (1) WITH TIES plant FROM production GROUP BY ROLLUP(plant) ORDER BY GROUPING(plant)",
    );
    assert_eq!(rs.rows.len(), 2);
    assert!(rs.rows.contains(&vec![I(1)]) && rs.rows.contains(&vec![I(2)]));
}

#[test]
fn grouped_order_keys_bind_in_their_source_scope() {
    use SqlValue::{Int as I, Null as N};
    let rs =
        query("SELECT TOP (2) plant FROM production GROUP BY ROLLUP(plant) ORDER BY SUM(qty) DESC");
    assert_eq!(rs.rows, vec![vec![N], vec![I(1)]]);
    let rs = query(
        "SELECT DISTINCT GROUPING_ID(plant) AS mask FROM production GROUP BY ROLLUP(plant) ORDER BY GROUPING_ID(plant)",
    );
    assert_eq!(rs.rows, vec![vec![I(0)], vec![I(1)]]);
    let rs =
        query("SELECT plant FROM production GROUP BY plant ORDER BY GROUPING(plant), plant DESC");
    assert_eq!(rs.rows, vec![vec![I(2)], vec![I(1)]]);
    let rs = query(
        "SELECT TOP (1) WITH TIES plant FROM production GROUP BY ROLLUP(plant) ORDER BY SUM(qty) DESC",
    );
    assert_eq!(rs.rows, vec![vec![N]]);
}

#[test]
fn windows_see_the_combined_rollup_relation() {
    use SqlValue::{BigInt as B, Int as I, Null as N};
    let rs=query("SELECT plant,SUM(qty) AS total,
        ROW_NUMBER() OVER (ORDER BY SUM(qty) DESC) AS pos,
        SUM(SUM(qty)) OVER (ORDER BY SUM(qty) DESC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running,
        COUNT(*) OVER () AS groups_seen
        FROM production GROUP BY ROLLUP(plant) ORDER BY pos");
    assert_eq!(
        rs.rows,
        vec![
            vec![N, I(42), B(1), I(42), I(3)],
            vec![I(1), I(35), B(2), I(77), I(3)],
            vec![I(2), I(7), B(3), I(84), I(3)],
        ]
    );
}

#[test]
fn ranked_top_counts_distinct_output_rows() {
    use SqlValue::Int as I;
    assert_eq!(
        query("SELECT DISTINCT TOP (50) PERCENT plant FROM production ORDER BY plant").rows,
        vec![vec![I(1)]]
    );
    let rows =
        query("SELECT DISTINCT TOP (3) WITH TIES plant,line FROM production ORDER BY plant").rows;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2], vec![I(2), I(3)]);
}

#[test]
fn ranked_top_sorts_window_output_and_keeps_duplicate_labels() {
    use SqlValue::{BigInt as B, Int as I};
    assert_eq!(query("SELECT TOP (50) PERCENT ROW_NUMBER() OVER(ORDER BY qty DESC) AS pos, qty FROM production ORDER BY pos").rows, vec![vec![B(1), I(20)],vec![B(2), I(10)]]);
    assert_eq!(
        query("SELECT TOP (25) PERCENT plant AS k,qty AS k FROM production ORDER BY qty DESC").rows,
        vec![vec![I(1), I(20)]]
    );
}

#[test]
fn rank_hidden_keys_ties_and_errors() {
    use SqlValue::Int as I;
    assert_eq!(
        query("SELECT TOP (25) PERCENT plant FROM production ORDER BY qty + 3").rows,
        vec![vec![I(1)]]
    );
    assert_eq!(
        query("SELECT TOP (25) PERCENT WITH TIES plant FROM production ORDER BY plant").rows,
        vec![vec![I(1)]; 3]
    );
    assert_eq!(query("SELECT TOP (1) WITH TIES plant FROM production GROUP BY ROLLUP(plant) ORDER BY SUM(qty)").rows,vec![vec![I(2)]]);
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let err = s.execute_batch("SELECT TOP (1) WITH TIES 42").unwrap_err();
    assert_eq!((err.number, err.severity), (1062, 16));
    assert_eq!(
        s.execute_batch(
            "SELECT DISTINCT TOP (10) PERCENT a FROM (SELECT 1 AS a, 2 AS b) x ORDER BY b"
        )
        .unwrap_err()
        .number,
        145
    );
}
