use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, ResultSet, SqlValue};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDbDir {
    path: PathBuf,
}

impl TempDbDir {
    fn new(prefix: &str) -> Self {
        let id = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "pockettsql_{prefix}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDbDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn first_rs(outputs: &[ExecOutput]) -> &ResultSet {
    outputs
        .iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(rs),
            _ => None,
        })
        .expect("expected a ResultSet output")
}

fn rs_strings(rs: &ResultSet) -> Vec<String> {
    rs.rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|v| match v {
                    SqlValue::Null => "NULL".to_string(),
                    SqlValue::Bit(b) => if *b { "1" } else { "0" }.to_string(),
                    SqlValue::TinyInt(x) => x.to_string(),
                    SqlValue::SmallInt(x) => x.to_string(),
                    SqlValue::Int(x) => x.to_string(),
                    SqlValue::BigInt(x) => x.to_string(),
                    SqlValue::Real(x) => format!("{x:.4}"),
                    SqlValue::Float(x) => format!("{x:.4}"),
                    SqlValue::Decimal(d) => d.to_string(),
                    SqlValue::String(s) => s.clone(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn bulk_insert(
    sess: &mut pockettsql_engine::Session,
    table: &str,
    cols: &str,
    mut make_tuple: impl FnMut(usize) -> String,
    count: usize,
) {
    let batch_size = 500;
    let mut i = 0;
    while i < count {
        let end = (i + batch_size).min(count);
        let mut vals = Vec::with_capacity(end - i);
        for k in i..end {
            vals.push(make_tuple(k));
        }
        let sql = format!("INSERT INTO {table} ({cols}) VALUES {};", vals.join(", "));
        sess.execute_batch(&sql).unwrap();
        i = end;
    }
}

#[test]
fn update_statistics_mcv_histogram_and_showplan() {
    let tmp = TempDbDir::new("stats_showplan");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst.clone());
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE StatsDb;
         GO
         USE StatsDb;
         CREATE TABLE dbo.Events (
             Id INT PRIMARY KEY,
             Status NVARCHAR(20) NOT NULL,
             Score INT NOT NULL,
             CustomerId INT NOT NULL
         );
         CREATE INDEX IX_Events_Status ON dbo.Events (Status);
         CREATE INDEX IX_Events_Score ON dbo.Events (Score);",
    )
    .unwrap();

    // 5,000 rows: 70% (3,500) have Status='HOT', 30% (1,500) spread across 'S_0'..'S_29'
    bulk_insert(
        &mut sess,
        "dbo.Events",
        "Id, Status, Score, CustomerId",
        |i| {
            let status = if i % 10 < 7 {
                "N'HOT'".to_string()
            } else {
                format!("N'S_{}'", i % 30)
            };
            format!("({}, {status}, {}, {})", i + 1, (i * 7) % 1000, (i % 50) + 1)
        },
        5000,
    );

    sess.execute_batch("UPDATE STATISTICS dbo.Events WITH FULLSCAN;")
        .unwrap();

    // Verify __sys_table_stats and __sys_column_stats populated with MCV + histogram
    let stats_db_path = inst.parallel_read_db_path("StatsDb").unwrap();
    let stats_conn = rusqlite::Connection::open(stats_db_path).unwrap();
    let mut s_stmt = stats_conn
        .prepare(
            "SELECT ts.row_count, cs.column_name, cs.ndv, cs.mcv_json, cs.histogram_json
             FROM __sys_table_stats ts
             JOIN __sys_column_stats cs ON ts.object_id = cs.object_id
             WHERE cs.column_name COLLATE BINARY IN ('Status', 'Score')
             ORDER BY cs.column_name COLLATE BINARY;",
        )
        .unwrap();
    let stats_rows: Vec<(i64, String, i64, String, String)> = s_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(stats_rows.len(), 2);

    let score_row = &stats_rows[0];
    let status_row = &stats_rows[1];
    assert_eq!(score_row.0, 5000);
    assert_eq!(status_row.0, 5000);
    let status_mcv = &status_row.3;
    assert!(
        status_mcv.contains("\"freq\":0.7}"),
        "expected the frequency of HOT as MCV in status stats, got: {status_mcv}"
    );
    let score_hist = &score_row.4;
    assert!(
        score_hist.contains("\"bound\"") && score_hist.len() > 20,
        "expected 16-bucket histogram bounds for Score, got: {score_hist}"
    );

    // Check SHOWPLAN_TEXT & SHOWPLAN_XML
    sess.execute_batch("SET SHOWPLAN_TEXT ON;").unwrap();
    let sp_hot = sess
        .execute_batch(
            "SELECT e1.Id, e2.Score
             FROM dbo.Events e1
             JOIN dbo.Events e2 ON e1.CustomerId = e2.CustomerId
             WHERE e1.Status = N'HOT' AND e2.Score = 42;",
        )
        .unwrap();
    let lines = rs_strings(first_rs(&sp_hot)).join("\n");
    assert!(
        lines.contains("Hash Match") || lines.contains("Merge Join") || lines.contains("Nested Loops"),
        "expected CBO join operator in SHOWPLAN_TEXT:\n{lines}"
    );
    assert!(
        lines.contains("Index Seek(OBJECT:(dbo.Events.[IX_Events_Score])"),
        "expected Index Seek on selective predicate e2.Score = 42:\n{lines}"
    );
    assert!(lines.contains("EstRows="), "expected EstRows in SHOWPLAN_TEXT:\n{lines}");
    sess.execute_batch("SET SHOWPLAN_TEXT OFF;").unwrap();

    sess.execute_batch("SET SHOWPLAN_XML ON;").unwrap();
    let sp_xml = sess
        .execute_batch(
            "SELECT e1.Id, e2.Score
             FROM dbo.Events e1
             JOIN dbo.Events e2 ON e1.CustomerId = e2.CustomerId
             WHERE e2.Score < 50;",
        )
        .unwrap();
    let xml_rs = first_rs(&sp_xml);
    assert_eq!(
        xml_rs.columns[0].name,
        "Microsoft SQL Server 2005 XML Showplan"
    );
    let xml = rs_strings(xml_rs).join("");
    assert!(xml.contains("<ShowPlanXML") && xml.contains("EstimateRows=") && xml.contains("EstimatedTotalSubtreeCost="), "unexpected XML showplan: {xml}");
    sess.execute_batch("SET SHOWPLAN_XML OFF;").unwrap();
}

#[test]
fn hash_merge_loop_join_differential_parity() {
    let tmp = TempDbDir::new("join_parity");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE ParityDb;
         GO
         USE ParityDb;
         CREATE TABLE dbo.L (
             Id INT PRIMARY KEY,
             K_Int INT NULL,
             K_Txt NVARCHAR(20) NULL,
             ValL NVARCHAR(20) NOT NULL
         );
         CREATE TABLE dbo.R (
             Id INT PRIMARY KEY,
             K_Big BIGINT NULL,
             K_Dec DECIMAL(10, 2) NULL,
             K_Txt NVARCHAR(20) NULL,
             ValR NVARCHAR(20) NOT NULL
         );
         -- Duplicates, NULL keys, cross-type numeric equality (10 = 10.00), CI_AS trailing spaces & case
         INSERT INTO dbo.L VALUES
             (1, 10, N'Alpha  ', N'L1'),
             (2, 10, N'alpha',   N'L2'),
             (3, 20, N'Beta',    N'L3'),
             (4, NULL, NULL,     N'L_Null'),
             (5, 30, N'OnlyL',   N'L5');
         INSERT INTO dbo.R VALUES
             (101, 10, 10.00, N'ALPHA', N'R1'),
             (102, 10, 10.00, N'alpha ', N'R2'),
             (103, 20, 20.50, N'BETA',  N'R3'),
             (104, NULL, NULL, NULL,    N'R_Null'),
             (105, 40, 40.00, N'OnlyR', N'R5');",
    )
    .unwrap();

    let queries = [
        // INNER joins: INT = BIGINT, INT = DECIMAL, NVARCHAR CI_AS
        ("INNER", "SELECT l.Id, r.Id FROM dbo.L l INNER {HINT} JOIN dbo.R r ON l.K_Int = r.K_Big ORDER BY l.Id, r.Id"),
        ("INNER_DEC", "SELECT l.Id, r.Id FROM dbo.L l INNER {HINT} JOIN dbo.R r ON l.K_Int = r.K_Dec ORDER BY l.Id, r.Id"),
        ("INNER_TXT", "SELECT l.Id, r.Id FROM dbo.L l INNER {HINT} JOIN dbo.R r ON l.K_Txt = r.K_Txt ORDER BY l.Id, r.Id"),
        // LEFT / RIGHT / FULL with OPTION hints
        ("LEFT", "SELECT l.Id, r.Id FROM dbo.L l LEFT OUTER JOIN dbo.R r ON l.K_Int = r.K_Big ORDER BY l.Id, r.Id OPTION ({OPT})"),
        ("RIGHT", "SELECT l.Id, r.Id FROM dbo.L l RIGHT OUTER JOIN dbo.R r ON l.K_Int = r.K_Big ORDER BY l.Id, r.Id OPTION ({OPT})"),
        ("FULL", "SELECT l.Id, r.Id FROM dbo.L l FULL OUTER JOIN dbo.R r ON l.K_Int = r.K_Big ORDER BY l.Id, r.Id OPTION ({OPT})"),
    ];

    for (label, template) in queries {
        let mut baseline: Option<Vec<String>> = None;
        for (join_kw, opt_kw, showplan_kw) in [
            ("HASH", "HASH JOIN", "Hash Match"),
            ("MERGE", "MERGE JOIN", "Merge Join"),
            ("LOOP", "LOOP JOIN", "Nested Loops"),
        ] {
            let sql = template.replace("{HINT}", join_kw).replace("{OPT}", opt_kw);

            // Check SHOWPLAN confirms exact requested join operator
            sess.execute_batch("SET SHOWPLAN_TEXT ON;").unwrap();
            let sp = sess.execute_batch(&sql).unwrap();
            let sp_text = rs_strings(first_rs(&sp)).join("\n");
            sess.execute_batch("SET SHOWPLAN_TEXT OFF;").unwrap();
            assert!(
                sp_text.contains(showplan_kw),
                "[{label}] expected {showplan_kw} for {join_kw}/{opt_kw}, got:\n{sp_text}"
            );

            // Execute & compare result rows deterministically
            let res = sess.execute_batch(&sql).unwrap();
            let mut rows = rs_strings(first_rs(&res));
            rows.sort(); // secondary safety for NULL ordering edge cases across joins
            if let Some(ref base) = baseline {
                assert_eq!(
                    &rows, base,
                    "[{label}] {join_kw}/{opt_kw} diverged from baseline!"
                );
            } else {
                baseline = Some(rows);
            }
        }
    }

    // Verify expected match counts explicitly (L1,L2 x R1,R2 = 4 matches + L3 x R3 = 1 match = 5)
    let cnt_res = sess
        .execute_batch(
            "SELECT l.Id, r.Id FROM dbo.L l INNER HASH JOIN dbo.R r ON l.K_Txt = r.K_Txt ORDER BY l.Id, r.Id;",
        )
        .unwrap();
    assert_eq!(first_rs(&cnt_res).rows.len(), 5);
}

#[test]
fn equivalence_class_join_reordering_and_predicate_pushdown() {
    let tmp = TempDbDir::new("equiv_reordering");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE EqDb;
         GO
         USE EqDb;
         CREATE TABLE dbo.BigA (k INT PRIMARY KEY, payload INT);
         CREATE TABLE dbo.MidB (k INT PRIMARY KEY, ref_c INT);
         CREATE TABLE dbo.SmallC (k INT PRIMARY KEY, tag NVARCHAR(20));
         CREATE TABLE dbo.Orders (id INT PRIMARY KEY, customer_id INT NOT NULL, amount INT NOT NULL);
         CREATE INDEX IX_Orders_Cust ON dbo.Orders (customer_id);
         CREATE TABLE dbo.Customers (id INT PRIMARY KEY, name NVARCHAR(40) NOT NULL);",
    )
    .unwrap();

    bulk_insert(&mut sess, "dbo.BigA", "k, payload", |i| format!("({}, {})", i + 1, i * 10), 2000);
    bulk_insert(&mut sess, "dbo.MidB", "k, ref_c", |i| format!("({}, {})", i + 1, (i % 500) + 1), 1000);
    bulk_insert(&mut sess, "dbo.SmallC", "k, tag", |i| format!("({}, N'C{}')", i + 1, i + 1), 100);
    bulk_insert(
        &mut sess,
        "dbo.Orders",
        "id, customer_id, amount",
        |i| format!("({}, {}, {})", i + 1, (i % 200) + 1, (i % 50) + 10),
        1000,
    );
    bulk_insert(&mut sess, "dbo.Customers", "id, name", |i| format!("({}, N'Cust_{}')", i + 1, i + 1), 200);

    sess.execute_batch(
        "UPDATE STATISTICS dbo.BigA;
         UPDATE STATISTICS dbo.MidB;
         UPDATE STATISTICS dbo.SmallC;
         UPDATE STATISTICS dbo.Orders;
         UPDATE STATISTICS dbo.Customers;",
    )
    .unwrap();

    // 1. Transitive equivalence class: a.k = b.k AND b.k = c.k AND c.k = 42 => seeks a.k=42, b.k=42, c.k=42
    let eq_q = "SELECT a.k, a.payload, b.ref_c, c.tag
                FROM dbo.BigA a
                INNER JOIN dbo.MidB b ON a.k = b.k
                INNER JOIN dbo.SmallC c ON b.k = c.k
                WHERE c.k = 42;";

    sess.execute_batch("SET SHOWPLAN_TEXT ON;").unwrap();
    let sp_eq = rs_strings(first_rs(&sess.execute_batch(eq_q).unwrap())).join("\n");
    sess.execute_batch("SET SHOWPLAN_TEXT OFF;").unwrap();
    // All 3 base tables should get Index Seek via equivalence-class constant propagation!
    let seek_count = sp_eq.matches("Index Seek").count();
    assert_eq!(
        seek_count, 3,
        "expected 3 Index Seeks from transitive equivalence propagation (a.k=42, b.k=42, c.k=42):\n{sp_eq}"
    );

    let eq_res = rs_strings(first_rs(&sess.execute_batch(eq_q).unwrap()));
    assert_eq!(eq_res, vec!["42|410|42|C42"]);

    // 2. Derived table predicate pushdown + trivial 1 = 1 folding + FORCE ORDER comparison
    let derived_q = "SELECT o.id, o.amount, c.name
                     FROM (SELECT id, customer_id, amount FROM dbo.Orders) AS o
                     INNER JOIN dbo.Customers c ON o.customer_id = c.id
                     WHERE c.id = 17 AND 1 = 1
                     ORDER BY o.id;";
    let force_q = "SELECT a.k, a.payload, b.ref_c, c.tag
                   FROM dbo.BigA a
                   INNER JOIN dbo.MidB b ON a.k = b.k
                   INNER JOIN dbo.SmallC c ON b.k = c.k
                   WHERE c.k = 42
                   OPTION (FORCE ORDER);";

    let der_res = rs_strings(first_rs(&sess.execute_batch(derived_q).unwrap()));
    assert_eq!(der_res.len(), 5); // 1000 / 200 = 5 orders for customer 17
    assert!(der_res.iter().all(|r| r.ends_with("|Cust_17")));

    sess.execute_batch("SET SHOWPLAN_TEXT ON;").unwrap();
    let sp_der = rs_strings(first_rs(&sess.execute_batch(derived_q).unwrap())).join("\n");
    sess.execute_batch("SET SHOWPLAN_TEXT OFF;").unwrap();
    assert!(
        sp_der.contains("IX_Orders_Cust"),
        "expected predicate pushdown & equivalence propagation to unlock IX_Orders_Cust seek:\n{sp_der}"
    );

    let force_res = rs_strings(first_rs(&sess.execute_batch(force_q).unwrap()));
    assert_eq!(force_res, vec!["42|410|42|C42"]);
}

#[test]
fn parallel_two_phase_hash_aggregate_and_top_n_parity() {
    let tmp = TempDbDir::new("parallel_agg_topn");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE AggDb;
         GO
         USE AggDb;
         CREATE TABLE dbo.Sales (
             Id INT PRIMARY KEY,
             Region NVARCHAR(16) NOT NULL,
             Tier INT NOT NULL,
             Qty INT NULL,
             Amount DECIMAL(10, 2) NOT NULL
         );",
    )
    .unwrap();

    bulk_insert(
        &mut sess,
        "dbo.Sales",
        "Id, Region, Tier, Qty, Amount",
        |i| {
            let reg = match i % 5 {
                0 => "N'NA'",
                1 => "N'EU'",
                2 => "N'APAC'",
                3 => "N'LATAM'",
                _ => "N'MEA'",
            };
            let qty = if i % 7 == 0 {
                "NULL".to_string()
            } else {
                ((i % 20) + 1).to_string()
            };
            format!(
                "({}, {reg}, {}, {qty}, {}.50)",
                i + 1,
                (i % 12) + 1,
                (i % 100) + 10
            )
        },
        12_000,
    );
    sess.execute_batch("UPDATE STATISTICS dbo.Sales;").unwrap();

    let agg_q_par = "SELECT TOP 10
                        Region,
                        Tier,
                        COUNT(*) AS CntAll,
                        COUNT(Qty) AS CntQty,
                        COUNT(DISTINCT Qty) AS CntDistQty,
                        SUM(Qty) AS SumQty,
                        AVG(Qty) AS AvgQty,
                        MIN(Amount) AS MinAmt,
                        MAX(Amount) AS MaxAmt
                     FROM dbo.Sales
                     GROUP BY Region, Tier
                     HAVING COUNT(*) >= 150
                     ORDER BY SumQty DESC, Region ASC, Tier ASC
                     OPTION (MAXDOP 4);";

    let agg_q_seq = agg_q_par.replace("OPTION (MAXDOP 4)", "OPTION (MAXDOP 1)");

    sess.execute_batch("SET SHOWPLAN_TEXT ON;").unwrap();
    let sp_par = rs_strings(first_rs(&sess.execute_batch(agg_q_par).unwrap())).join("\n");
    sess.execute_batch("SET SHOWPLAN_TEXT OFF;").unwrap();
    assert!(
        sp_par.contains("Parallel Hash Match(Aggregate") && sp_par.contains("Sort(TOP 10"),
        "expected Parallel Hash Match Aggregate & TopN Sort in plan:\n{sp_par}"
    );

    let r_par = rs_strings(first_rs(&sess.execute_batch(agg_q_par).unwrap()));
    let r_seq = rs_strings(first_rs(&sess.execute_batch(&agg_q_seq).unwrap()));
    assert_eq!(r_par.len(), 10);
    assert_eq!(r_par, r_seq, "MAXDOP 4 vs MAXDOP 1 aggregate mismatch");

    // OFFSET / FETCH parity
    let page_q_par = "SELECT Region, SUM(Qty) AS S
                      FROM dbo.Sales
                      GROUP BY Region
                      ORDER BY Region ASC
                      OFFSET 1 ROWS FETCH NEXT 3 ROWS ONLY
                      OPTION (MAXDOP 4);";
    let page_q_seq = page_q_par.replace("OPTION (MAXDOP 4)", "OPTION (MAXDOP 1)");
    let p1 = rs_strings(first_rs(&sess.execute_batch(page_q_par).unwrap()));
    let p2 = rs_strings(first_rs(&sess.execute_batch(&page_q_seq).unwrap()));
    assert_eq!(p1.len(), 3);
    assert_eq!(p1, p2);
}

#[test]
fn unindexed_large_join_speedup_benchmark() {
    let tmp = TempDbDir::new("large_unindexed_join");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE BenchDb;
         GO
         USE BenchDb;
         -- Neither join column has any index!
         CREATE TABLE dbo.LeftBig (id INT PRIMARY KEY, join_k INT NOT NULL, v INT NOT NULL);
         CREATE TABLE dbo.RightBig (id INT PRIMARY KEY, join_k INT NOT NULL, v INT NOT NULL);",
    )
    .unwrap();

    bulk_insert(
        &mut sess,
        "dbo.LeftBig",
        "id, join_k, v",
        |i| format!("({}, {}, {})", i + 1, (i * 13) % 25_000, i % 100),
        25_000,
    );
    bulk_insert(
        &mut sess,
        "dbo.RightBig",
        "id, join_k, v",
        |i| format!("({}, {}, {})", i + 1, (i * 17) % 25_000, i % 50),
        25_000,
    );
    sess.execute_batch(
        "UPDATE STATISTICS dbo.LeftBig;
         UPDATE STATISTICS dbo.RightBig;",
    )
    .unwrap();

    let hash_q = "SELECT COUNT_BIG(*), SUM(l.v + r.v)
                  FROM dbo.LeftBig l
                  INNER HASH JOIN dbo.RightBig r ON l.join_k = r.join_k
                  OPTION (MAXDOP 4);";
    let auto_q = "SELECT COUNT_BIG(*), SUM(l.v + r.v)
                  FROM dbo.LeftBig l
                  INNER JOIN dbo.RightBig r ON l.join_k = r.join_k;";

    sess.execute_batch("SET SHOWPLAN_TEXT ON;").unwrap();
    let sp_auto = rs_strings(first_rs(&sess.execute_batch(auto_q).unwrap())).join("\n");
    sess.execute_batch("SET SHOWPLAN_TEXT OFF;").unwrap();
    assert!(
        sp_auto.contains("Hash Match"),
        "expected CBO to pick Hash Match on 25Kx25K unindexed join:\n{sp_auto}"
    );

    let t0 = Instant::now();
    let out_hash = sess.execute_batch(hash_q).unwrap();
    let hash_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let out_auto = sess.execute_batch(auto_q).unwrap();
    let res_hash = first_rs(&out_hash);
    let res_auto = first_rs(&out_auto);
    assert_eq!(rs_strings(res_hash), rs_strings(res_auto));

    println!(
        "25Kx25K unindexed HashJoin + agg finished in {hash_ms:.1} ms, result = {:?}",
        rs_strings(res_hash)
    );
    // In debug mode, 25Kx25K still completes well under 5s; assert sane bound (< 10s even under CI load)
    assert!(hash_ms < 10_000.0, "unindexed 25Kx25K join too slow: {hash_ms:.1} ms");
}
