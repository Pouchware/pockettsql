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

fn showplan_text(sess: &mut pockettsql_engine::Session, sql: &str) -> String {
    sess.execute_batch("SET SHOWPLAN_TEXT ON;").unwrap();
    let res = sess.execute_batch(sql);
    let _ = sess.execute_batch("SET SHOWPLAN_TEXT OFF;");
    let outputs = res.expect("SHOWPLAN_TEXT query failed");
    rs_strings(first_rs(&outputs)).join("\n")
}

#[test]
fn pg19_eager_aggregation_star_join_parity() {
    let tmp = TempDbDir::new("pg19_eager_agg");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE EagerDb;
         GO
         USE EagerDb;
         CREATE TABLE dbo.Dim (
             Id INT PRIMARY KEY,
             Category NVARCHAR(20) NOT NULL
         );
         CREATE TABLE dbo.Fact (
             Id INT PRIMARY KEY,
             DimId INT NOT NULL,
             Amt INT NOT NULL,
             OptVal INT NULL
         );",
    )
    .unwrap();

    bulk_insert(
        &mut sess,
        "dbo.Dim",
        "Id, Category",
        |i| format!("({}, N'CAT_{}')", i + 1, i % 4),
        20,
    );
    bulk_insert(
        &mut sess,
        "dbo.Fact",
        "Id, DimId, Amt, OptVal",
        |i| {
            let opt = if i % 5 == 0 {
                "NULL".to_string()
            } else {
                ((i % 100) + 1).to_string()
            };
            format!("({}, {}, {}, {opt})", i + 1, (i % 20) + 1, ((i * 13) % 50) + 1)
        },
        5000,
    );

    sess.execute_batch("UPDATE STATISTICS dbo.Dim WITH FULLSCAN; UPDATE STATISTICS dbo.Fact WITH FULLSCAN;")
        .unwrap();

    let sql_eager = "SELECT d.Category, COUNT(*) AS Cnt, COUNT(f.OptVal) AS OptCnt,
                            SUM(f.Amt) AS TotalAmt, AVG(f.Amt) AS AvgAmt,
                            MIN(f.Amt) AS MinAmt, MAX(f.Amt) AS MaxAmt
                     FROM dbo.Fact f
                     INNER JOIN dbo.Dim d ON f.DimId = d.Id
                     GROUP BY d.Category
                     ORDER BY d.Category;";

    let sp = showplan_text(&mut sess, sql_eager);
    assert!(
        sp.contains("Eager Partial Aggregate") && sp.contains("Final Combine Aggregate"),
        "expected Eager Partial Aggregate + Final Combine Aggregate in SHOWPLAN_TEXT:\n{sp}"
    );

    let r_eager = rs_strings(first_rs(&sess.execute_batch(sql_eager).unwrap()));
    let r_forced = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT d.Category, COUNT(*) AS Cnt, COUNT(f.OptVal) AS OptCnt,
                        SUM(f.Amt) AS TotalAmt, AVG(f.Amt) AS AvgAmt,
                        MIN(f.Amt) AS MinAmt, MAX(f.Amt) AS MaxAmt
                 FROM dbo.Fact f
                 INNER JOIN dbo.Dim d ON f.DimId = d.Id
                 GROUP BY d.Category
                 ORDER BY d.Category
                 OPTION (FORCE ORDER);",
            )
            .unwrap(),
    ));
    assert_eq!(r_eager, r_forced, "Eager Aggregation result must match full aggregate identically");
    assert_eq!(r_eager.len(), 4);
}

#[test]
fn pg19_memoize_lru_cache_nested_loop_parity() {
    let tmp = TempDbDir::new("pg19_memoize");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE MemoDb;
         GO
         USE MemoDb;
         CREATE TABLE dbo.Dim (
             Id INT PRIMARY KEY,
             Label NVARCHAR(20) NOT NULL
         );
         CREATE TABLE dbo.Fact (
             Id INT PRIMARY KEY,
             DimId INT NOT NULL,
             Weight INT NOT NULL
         );",
    )
    .unwrap();

    bulk_insert(
        &mut sess,
        "dbo.Dim",
        "Id, Label",
        |i| format!("({}, N'D_{}')", i + 1, i + 1),
        50,
    );
    // Repeat only 8 distinct DimIds across 2,000 rows (plus unmatched key 999 for LEFT/ANTI parity)
    bulk_insert(
        &mut sess,
        "dbo.Fact",
        "Id, DimId, Weight",
        |i| {
            let dk = if i % 10 == 0 { 999 } else { (i % 8) + 1 };
            format!("({}, {dk}, {})", i + 1, i % 100)
        },
        2000,
    );

    sess.execute_batch("UPDATE STATISTICS dbo.Dim WITH FULLSCAN; UPDATE STATISTICS dbo.Fact WITH FULLSCAN;")
        .unwrap();

    // INNER JOIN with Memoize under LOOP JOIN
    let sql_inner = "SELECT f.Id, d.Label
                     FROM dbo.Fact f
                     INNER JOIN dbo.Dim d ON f.DimId = d.Id
                     ORDER BY f.Id
                     OPTION (LOOP JOIN);";
    let sp_inner = showplan_text(&mut sess, sql_inner);
    assert!(
        sp_inner.contains("Memoize("),
        "expected Memoize cache node under NestedLoopJoin:\n{sp_inner}"
    );
    let r_memo_inner = rs_strings(first_rs(&sess.execute_batch(sql_inner).unwrap()));
    let r_hash_inner = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT f.Id, d.Label
                 FROM dbo.Fact f
                 INNER JOIN dbo.Dim d ON f.DimId = d.Id
                 ORDER BY f.Id
                 OPTION (HASH JOIN);",
            )
            .unwrap(),
    ));
    assert_eq!(r_memo_inner, r_hash_inner);

    // LEFT JOIN with Memoize (caching empty misses cleanly)
    let sql_left = "SELECT f.Id, d.Label
                    FROM dbo.Fact f
                    LEFT JOIN dbo.Dim d ON f.DimId = d.Id
                    ORDER BY f.Id
                    OPTION (LOOP JOIN);";
    let sp_left = showplan_text(&mut sess, sql_left);
    assert!(
        sp_left.contains("Memoize("),
        "expected Memoize for LEFT JOIN:\n{sp_left}"
    );
    let r_memo_left = rs_strings(first_rs(&sess.execute_batch(sql_left).unwrap()));
    let r_hash_left = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT f.Id, d.Label
                 FROM dbo.Fact f
                 LEFT JOIN dbo.Dim d ON f.DimId = d.Id
                 ORDER BY f.Id
                 OPTION (HASH JOIN);",
            )
            .unwrap(),
    ));
    assert_eq!(r_memo_left, r_hash_left);

    // ANTI JOIN (NOT EXISTS) with Memoize
    let sql_anti = "SELECT f.Id
                    FROM dbo.Fact f
                    WHERE NOT EXISTS (SELECT 1 FROM dbo.Dim d WHERE d.Id = f.DimId)
                    ORDER BY f.Id
                    OPTION (LOOP JOIN);";
    let sp_anti = showplan_text(&mut sess, sql_anti);
    assert!(
        sp_anti.contains("Memoize(") && sp_anti.contains("Left Anti Semi Join"),
        "expected Memoize + AntiJoin:\n{sp_anti}"
    );
    let r_memo_anti = rs_strings(first_rs(&sess.execute_batch(sql_anti).unwrap()));
    assert_eq!(r_memo_anti.len(), 200);
}

#[test]
fn pg19_work_mem_grace_hash_spill_and_skew_bucket_parity() {
    let tmp = TempDbDir::new("pg19_spill");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng_spill = Engine::new(inst.clone());
    // Force tiny 16 KiB work_mem to exercise multi-batch disk spill + MCV skewBucket
    eng_spill.set_work_mem_bytes(16 * 1024);

    let tmp_ref = TempDbDir::new("pg19_ref_mem");
    let inst_ref = Instance::open_dir(&tmp_ref.path).unwrap();
    let eng_mem = Engine::new(inst_ref);
    eng_mem.set_work_mem_bytes(64 * 1024 * 1024);

    for eng in [&eng_spill, &eng_mem] {
        let mut s = eng.open_session("master", "sa").unwrap();
        s.execute_batch(
            "CREATE DATABASE SpillDb;
             GO
             USE SpillDb;
             CREATE TABLE dbo.L (
                 Id INT PRIMARY KEY,
                 K INT NULL,
                 Pad NVARCHAR(60) NOT NULL
             );
             CREATE TABLE dbo.R (
                 Id INT PRIMARY KEY,
                 K INT NULL,
                 Pad NVARCHAR(60) NOT NULL
             );",
        )
        .unwrap();

        // Skewed L: 35% key 999 (heavy MCV), some NULLs, remainder keys 1..=1500
        bulk_insert(
            &mut s,
            "dbo.L",
            "Id, K, Pad",
            |i| {
                let k = if i % 100 == 0 {
                    "NULL".to_string()
                } else if i % 10 < 3 {
                    "999".to_string()
                } else {
                    ((i % 1500) + 1).to_string()
                };
                format!("({}, {k}, N'LEFT_PAYLOAD_ROW_{i:06}')", i + 1)
            },
            2500,
        );

        // R: duplicates on 999, overlapping keys 1..=1200, non-overlapping keys 1600..=1800, NULLs
        bulk_insert(
            &mut s,
            "dbo.R",
            "Id, K, Pad",
            |i| {
                let k = if i % 90 == 0 {
                    "NULL".to_string()
                } else if i % 20 == 1 {
                    "999".to_string()
                } else if i < 1200 {
                    (i + 1).to_string()
                } else {
                    (i + 400).to_string()
                };
                format!("({}, {k}, N'RIGHT_PAYLOAD_ROW_{i:06}')", i + 1)
            },
            1600,
        );
        s.execute_batch("UPDATE STATISTICS dbo.L WITH FULLSCAN; UPDATE STATISTICS dbo.R WITH FULLSCAN;")
            .unwrap();
    }

    let mut s_spill = eng_spill.open_session("SpillDb", "sa").unwrap();
    let mut s_mem = eng_mem.open_session("SpillDb", "sa").unwrap();

    let queries = [
        "SELECT l.Id, r.Id AS RId FROM dbo.L l INNER JOIN dbo.R r ON l.K = r.K ORDER BY l.Id, r.Id OPTION (HASH JOIN);",
        "SELECT l.Id, r.Id AS RId FROM dbo.L l LEFT JOIN dbo.R r ON l.K = r.K ORDER BY l.Id, r.Id OPTION (HASH JOIN);",
        "SELECT l.Id, r.Id AS RId FROM dbo.L l RIGHT JOIN dbo.R r ON l.K = r.K ORDER BY ISNULL(l.Id, -1), r.Id OPTION (HASH JOIN);",
        "SELECT l.Id, r.Id AS RId FROM dbo.L l FULL OUTER JOIN dbo.R r ON l.K = r.K ORDER BY ISNULL(l.Id, -1), ISNULL(r.Id, -1) OPTION (HASH JOIN);",
        "SELECT l.Id FROM dbo.L l WHERE EXISTS (SELECT 1 FROM dbo.R r WHERE r.K = l.K) ORDER BY l.Id OPTION (HASH JOIN);",
        "SELECT l.Id FROM dbo.L l WHERE NOT EXISTS (SELECT 1 FROM dbo.R r WHERE r.K = l.K) ORDER BY l.Id OPTION (HASH JOIN);",
    ];

    for q in queries {
        let mut a = rs_strings(first_rs(&s_spill.execute_batch(q).unwrap()));
        let mut b = rs_strings(first_rs(&s_mem.execute_batch(q).unwrap()));
        a.sort();
        b.sort();
        assert_eq!(a, b, "Grace Hash spill parity mismatch on query:\n{q}");
    }

    // Verify no spill directories leaked in temp_dir for this process
    let prefix = format!("pockettsql_hash_spill_{}_", std::process::id());
    let leaked: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .collect();
    assert!(leaked.is_empty(), "spill temp directories leaked: {leaked:?}");
}

#[test]
fn pg19_incremental_sort_and_geqo_12_table_join() {
    let tmp = TempDbDir::new("pg19_incsort_geqo");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE ScaleDb;
         GO
         USE ScaleDb;
         CREATE TABLE dbo.Items (
             Id INT PRIMARY KEY,
             CatId INT NOT NULL,
             Score INT NOT NULL
         );
         CREATE INDEX IX_Items_CatId ON dbo.Items (CatId);",
    )
    .unwrap();

    // Insert CatId monotonically clustered so correlation ~ 1.0
    bulk_insert(
        &mut sess,
        "dbo.Items",
        "Id, CatId, Score",
        |i| {
            let cat = (i / 100) + 1;
            let score = ((i * 37) % 1000) + 1;
            format!("({}, {cat}, {score})", i + 1)
        },
        3000,
    );
    sess.execute_batch("UPDATE STATISTICS dbo.Items WITH FULLSCAN;")
        .unwrap();

    // 1. IncrementalSort (`ORDER BY CatId, Score DESC` and `TOP 25`)
    let sql_inc = "SELECT Id, CatId, Score FROM dbo.Items ORDER BY CatId, Score DESC;";
    let sp_inc = showplan_text(&mut sess, sql_inc);
    assert!(
        sp_inc.contains("Incremental Sort(presorted=1"),
        "expected Incremental Sort(presorted=1 in SHOWPLAN_TEXT:\n{sp_inc}"
    );
    let r_inc = rs_strings(first_rs(&sess.execute_batch(sql_inc).unwrap()));
    let r_force = rs_strings(first_rs(
        &sess
            .execute_batch("SELECT Id, CatId, Score FROM dbo.Items ORDER BY CatId, Score DESC OPTION (FORCE ORDER);")
            .unwrap(),
    ));
    assert_eq!(r_inc.len(), 3000);
    assert_eq!(r_inc, r_force);

    let sql_inc_top = "SELECT TOP 25 Id, CatId, Score FROM dbo.Items ORDER BY CatId, Score DESC;";
    let sp_inc_top = showplan_text(&mut sess, sql_inc_top);
    assert!(
        sp_inc_top.contains("Incremental Sort(presorted=1, TOP 25"),
        "expected Incremental Sort TOP 25 in SHOWPLAN_TEXT:\n{sp_inc_top}"
    );
    let r_inc_top = rs_strings(first_rs(&sess.execute_batch(sql_inc_top).unwrap()));
    assert_eq!(r_inc_top, r_inc[..25].to_vec());

    // 2. GEQO join search over 12 tables (`n > 10`)
    for t in 1..=12 {
        sess.execute_batch(&format!(
            "CREATE TABLE dbo.T{t} (Id INT PRIMARY KEY, NextId INT NOT NULL, V INT NOT NULL);
             INSERT INTO dbo.T{t} VALUES (1, 1, {t}), (2, 2, {t});"
        ))
        .unwrap();
    }
    let joins_sql: String = (2..=12)
        .map(|t| format!("INNER JOIN dbo.T{t} t{t} ON t{}.NextId = t{t}.Id", t - 1))
        .collect::<Vec<_>>()
        .join(" ");
    let q12 = format!(
        "SELECT t1.Id, t12.V FROM dbo.T1 t1 {joins_sql} ORDER BY t1.Id;"
    );

    let t0 = Instant::now();
    let out12 = rs_strings(first_rs(&sess.execute_batch(&q12).unwrap()));
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(out12, vec!["1|12", "2|12"]);
    assert!(
        elapsed_ms < 500.0,
        "12-table GEQO plan+exec took too long: {elapsed_ms:.1} ms"
    );
}
