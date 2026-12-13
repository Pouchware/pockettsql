use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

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
fn pg19_stats_correlation_wald_mcv_and_mackert_lohman_costing() {
    let tmp = TempDbDir::new("pg19_stats_corr");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst.clone());
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE PgStatsDb;
         GO
         USE PgStatsDb;
         CREATE TABLE dbo.Metrics (
             Id INT PRIMARY KEY,
             MonoCol INT NOT NULL,
             ScrambledCol INT NOT NULL,
             SkewHot INT NOT NULL,
             FlatNoise INT NOT NULL
         );
         CREATE INDEX IX_Metrics_Mono ON dbo.Metrics (MonoCol);
         CREATE INDEX IX_Metrics_Scrambled ON dbo.Metrics (ScrambledCol);",
    )
    .unwrap();

    // 4,000 rows:
    // - MonoCol = i + 1 (correlation ~ +1.0)
    // - ScrambledCol = bit-like mix ((i * 2654435761) % 4000) (correlation ~ 0.0)
    // - SkewHot: value 999 has 40% (1,600 rows), remainder spread across 1..=200
    // - FlatNoise: i % 200 (20 rows each, uniform) -> Wald CI should prune weak uniform noise vs 999
    bulk_insert(
        &mut sess,
        "dbo.Metrics",
        "Id, MonoCol, ScrambledCol, SkewHot, FlatNoise",
        |i| {
            let mono = i + 1;
            let scrambled = (i.wrapping_mul(7919) ^ (i >> 3)) % 4000;
            let skew = if i % 10 < 4 { 999 } else { (i % 200) + 1 };
            let flat = (i % 200) + 1;
            format!("({}, {mono}, {scrambled}, {skew}, {flat})", i + 1)
        },
        4000,
    );

    sess.execute_batch("UPDATE STATISTICS dbo.Metrics WITH FULLSCAN;")
        .unwrap();

    let stats_db_path = inst.parallel_read_db_path("PgStatsDb").unwrap();
    let conn = rusqlite::Connection::open(stats_db_path).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT cs.column_name, cs.correlation, cs.mcv_json
             FROM __sys_column_stats cs
             ORDER BY cs.column_name COLLATE BINARY;",
        )
        .unwrap();
    let rows: Vec<(String, f64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    let mono_corr = rows
        .iter()
        .find(|r| r.0.eq_ignore_ascii_case("MonoCol"))
        .unwrap()
        .1;
    let scram_corr = rows
        .iter()
        .find(|r| r.0.eq_ignore_ascii_case("ScrambledCol"))
        .unwrap()
        .1;
    let skew_mcv = &rows
        .iter()
        .find(|r| r.0.eq_ignore_ascii_case("SkewHot"))
        .unwrap()
        .2;

    assert!(
        mono_corr > 0.90,
        "expected strong positive correlation for MonoCol, got {mono_corr}"
    );
    assert!(
        scram_corr.abs() < 0.25,
        "expected near-zero correlation for ScrambledCol, got {scram_corr}"
    );
    assert!(
        skew_mcv.contains("999"),
        "expected heavy-hitter 999 in SkewHot MCV list, got {skew_mcv}"
    );

    // For a medium-wide range (~8% of table = 320 rows):
    // - MonoCol (high correlation -> clustered sequential pages) favors Index Seek
    // - ScrambledCol (near-zero correlation -> random heap page lookups) favors Table Scan
    let plan_mono = showplan_text(
        &mut sess,
        "SELECT Id FROM dbo.Metrics WHERE MonoCol >= 100 AND MonoCol < 420;",
    );
    let plan_scram = showplan_text(
        &mut sess,
        "SELECT Id FROM dbo.Metrics WHERE ScrambledCol >= 100 AND ScrambledCol < 420;",
    );
    assert!(
        plan_mono.contains("Index Seek(OBJECT:(dbo.Metrics.[IX_Metrics_Mono])"),
        "expected clustered correlation to choose Index Seek for MonoCol:\n{plan_mono}"
    );
    assert!(
        plan_scram.contains("Table Scan(OBJECT:(dbo.Metrics"),
        "expected unclustered low-correlation range to choose Table Scan for ScrambledCol:\n{plan_scram}"
    );
}

#[test]
fn pg19_not_null_folding_and_outer_join_strength_reduction() {
    let tmp = TempDbDir::new("pg19_oj_reduce");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE OjDb;
         GO
         USE OjDb;
         CREATE TABLE dbo.Customers (
             Id INT PRIMARY KEY,
             Code INT NOT NULL
         );
         CREATE INDEX IX_Customers_Code ON dbo.Customers (Code);
         CREATE TABLE dbo.Orders (
             Id INT PRIMARY KEY,
             CustId INT NOT NULL,
             Status INT NOT NULL
         );
         CREATE INDEX IX_Orders_CustId ON dbo.Orders (CustId);
         INSERT INTO dbo.Customers VALUES (1, 10), (2, 20), (3, 30);
         INSERT INTO dbo.Orders VALUES (101, 1, 1), (102, 2, 2);",
    )
    .unwrap();
    sess.execute_batch("UPDATE STATISTICS dbo.Customers WITH FULLSCAN; UPDATE STATISTICS dbo.Orders WITH FULLSCAN;")
        .unwrap();

    // 1. NOT NULL folding: IS NOT DISTINCT FROM -> '=', IS NULL -> FALSE, COALESCE(non_null, fallback) -> col
    let sp_ndf = showplan_text(
        &mut sess,
        "SELECT Id FROM dbo.Customers WHERE Code IS NOT DISTINCT FROM 20;",
    );
    assert!(
        sp_ndf.contains("Index Seek(OBJECT:(dbo.Customers.[IX_Customers_Code])"),
        "expected NOT NULL folding IS NOT DISTINCT FROM -> Index Seek:\n{sp_ndf}"
    );
    let r_ndf = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT COALESCE(Code, -1) AS C FROM dbo.Customers WHERE Code IS NOT DISTINCT FROM 20;",
            )
            .unwrap(),
    ));
    assert_eq!(r_ndf, vec!["20"]);

    let r_is_null = rs_strings(first_rs(
        &sess
            .execute_batch("SELECT Id FROM dbo.Customers WHERE Code IS NULL;")
            .unwrap(),
    ));
    assert!(r_is_null.is_empty(), "NOT NULL column IS NULL must return 0 rows");

    // 2. Outer join strength reduction: LEFT JOIN -> INNER JOIN when strict predicate on RHS
    let sp_left_to_inner = showplan_text(
        &mut sess,
        "SELECT c.Id, o.Id AS OId
         FROM dbo.Customers c
         LEFT JOIN dbo.Orders o ON c.Id = o.CustId
         WHERE o.Status = 2;",
    );
    assert!(
        sp_left_to_inner.contains("Inner Join"),
        "expected LEFT JOIN with strict RHS WHERE o.Status = 2 to reduce to Inner Join:\n{sp_left_to_inner}"
    );
    assert!(
        !sp_left_to_inner.contains("Left Outer Join"),
        "LEFT JOIN should no longer be Left Outer Join:\n{sp_left_to_inner}"
    );
    let r_l2i = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT c.Id, o.Id AS OId
                 FROM dbo.Customers c
                 LEFT JOIN dbo.Orders o ON c.Id = o.CustId
                 WHERE o.Status = 2;",
            )
            .unwrap(),
    ));
    assert_eq!(r_l2i, vec!["2|102"]);

    // 3. LEFT JOIN ... WHERE rhs.not_null IS NULL -> AntiNullPad (`Left Anti Semi Join` + NULL-padded RHS)
    let sp_anti_null = showplan_text(
        &mut sess,
        "SELECT c.Id, o.Id AS OId
         FROM dbo.Customers c
         LEFT JOIN dbo.Orders o ON c.Id = o.CustId
         WHERE o.Id IS NULL;",
    );
    assert!(
        sp_anti_null.contains("Left Anti Semi Join"),
        "expected LEFT JOIN + o.Id IS NULL to reduce to AntiNullPad:\n{sp_anti_null}"
    );
    let r_anti_null = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT c.Id, o.Id AS OId
                 FROM dbo.Customers c
                 LEFT JOIN dbo.Orders o ON c.Id = o.CustId
                 WHERE o.Id IS NULL;",
            )
            .unwrap(),
    ));
    assert_eq!(r_anti_null, vec!["3|NULL"]);

    // 4. FULL JOIN -> LEFT JOIN when LHS has strict predicate, or INNER when both strict
    let sp_full_to_left = showplan_text(
        &mut sess,
        "SELECT c.Id, o.Id AS OId
         FROM dbo.Customers c
         FULL OUTER JOIN dbo.Orders o ON c.Id = o.CustId
         WHERE c.Code >= 10
         ORDER BY c.Id;",
    );
    assert!(
        sp_full_to_left.contains("Left Outer Join"),
        "expected FULL JOIN + strict LHS WHERE to reduce to Left Outer Join:\n{sp_full_to_left}"
    );
    let r_f2l = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT c.Id, o.Id AS OId
                 FROM dbo.Customers c
                 FULL OUTER JOIN dbo.Orders o ON c.Id = o.CustId
                 WHERE c.Code >= 10
                 ORDER BY c.Id;",
            )
            .unwrap(),
    ));
    assert_eq!(r_f2l, vec!["1|101", "2|102", "3|NULL"]);

    let sp_full_to_inner = showplan_text(
        &mut sess,
        "SELECT c.Id, o.Id AS OId
         FROM dbo.Customers c
         FULL OUTER JOIN dbo.Orders o ON c.Id = o.CustId
         WHERE c.Code >= 10 AND o.Status >= 1
         ORDER BY c.Id;",
    );
    assert!(
        sp_full_to_inner.contains("Inner Join"),
        "expected FULL JOIN + strict LHS & RHS WHERE to reduce to Inner Join:\n{sp_full_to_inner}"
    );
}

#[test]
fn pg19_semi_anti_subquery_decorrelation_and_not_in_null_guard() {
    let tmp = TempDbDir::new("pg19_semi_anti");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE SubqDb;
         GO
         USE SubqDb;
         CREATE TABLE dbo.Users (
             Id INT PRIMARY KEY,
             Name NVARCHAR(20) NOT NULL
         );
         CREATE TABLE dbo.Logins (
             Id INT PRIMARY KEY,
             UserId INT NOT NULL,
             OptUserId INT NULL
         );
         -- UserId=1 has duplicate logins (must not duplicate Users in IN/EXISTS!)
         INSERT INTO dbo.Users VALUES (1, N'Alice'), (2, N'Bob'), (3, N'Carol');
         INSERT INTO dbo.Logins VALUES (10, 1, 1), (11, 1, NULL), (12, 2, 2);",
    )
    .unwrap();
    sess.execute_batch("UPDATE STATISTICS dbo.Users WITH FULLSCAN; UPDATE STATISTICS dbo.Logins WITH FULLSCAN;")
        .unwrap();

    // 1. IN -> Left Semi Join (no duplicate rows for User 1)
    let sp_in = showplan_text(
        &mut sess,
        "SELECT u.Id, u.Name
         FROM dbo.Users u
         WHERE u.Id IN (SELECT l.UserId FROM dbo.Logins l)
         ORDER BY u.Id;",
    );
    assert!(
        sp_in.contains("Left Semi Join"),
        "expected IN subquery to decorrelate to Left Semi Join:\n{sp_in}"
    );
    let r_in = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT u.Id, u.Name
                 FROM dbo.Users u
                 WHERE u.Id IN (SELECT l.UserId FROM dbo.Logins l)
                 ORDER BY u.Id;",
            )
            .unwrap(),
    ));
    assert_eq!(r_in, vec!["1|Alice", "2|Bob"]);

    // 2. Correlated EXISTS -> Left Semi Join
    let sp_exists = showplan_text(
        &mut sess,
        "SELECT u.Id
         FROM dbo.Users u
         WHERE EXISTS (SELECT 1 FROM dbo.Logins l WHERE l.UserId = u.Id)
         ORDER BY u.Id;",
    );
    assert!(
        sp_exists.contains("Left Semi Join"),
        "expected correlated EXISTS to decorrelate to Left Semi Join:\n{sp_exists}"
    );
    let r_exists = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT u.Id
                 FROM dbo.Users u
                 WHERE EXISTS (SELECT 1 FROM dbo.Logins l WHERE l.UserId = u.Id)
                 ORDER BY u.Id;",
            )
            .unwrap(),
    ));
    assert_eq!(r_exists, vec!["1", "2"]);

    // 3. Correlated NOT EXISTS -> Left Anti Semi Join
    let sp_not_exists = showplan_text(
        &mut sess,
        "SELECT u.Id, u.Name
         FROM dbo.Users u
         WHERE NOT EXISTS (SELECT 1 FROM dbo.Logins l WHERE l.UserId = u.Id)
         ORDER BY u.Id;",
    );
    assert!(
        sp_not_exists.contains("Left Anti Semi Join"),
        "expected NOT EXISTS to decorrelate to Left Anti Semi Join:\n{sp_not_exists}"
    );
    let r_not_exists = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT u.Id, u.Name
                 FROM dbo.Users u
                 WHERE NOT EXISTS (SELECT 1 FROM dbo.Logins l WHERE l.UserId = u.Id)
                 ORDER BY u.Id;",
            )
            .unwrap(),
    ));
    assert_eq!(r_not_exists, vec!["3|Carol"]);

    // 4. Safe NOT NULL NOT IN -> Left Anti Semi Join
    let sp_not_in_safe = showplan_text(
        &mut sess,
        "SELECT u.Id
         FROM dbo.Users u
         WHERE u.Id NOT IN (SELECT l.UserId FROM dbo.Logins l);",
    );
    assert!(
        sp_not_in_safe.contains("Left Anti Semi Join"),
        "expected proven non-null NOT IN to decorrelate to Left Anti Semi Join:\n{sp_not_in_safe}"
    );
    let r_not_in_safe = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT u.Id
                 FROM dbo.Users u
                 WHERE u.Id NOT IN (SELECT l.UserId FROM dbo.Logins l);",
            )
            .unwrap(),
    ));
    assert_eq!(r_not_in_safe, vec!["3"]);

    // 5. NEGATIVE PATH: nullable NOT IN when RHS contains NULL MUST return 0 rows (3-valued SQL logic)
    let r_not_in_null = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT u.Id
                 FROM dbo.Users u
                 WHERE u.Id NOT IN (SELECT l.OptUserId FROM dbo.Logins l);",
            )
            .unwrap(),
    ));
    assert!(
        r_not_in_null.is_empty(),
        "NOT IN with NULL in subquery MUST yield 0 rows (got: {r_not_in_null:?})"
    );
}

#[test]
fn pg19_useless_oj_elim_self_join_elim_inner_unique_mixed_dp_and_minmax_shortcut() {
    let tmp = TempDbDir::new("pg19_sje_dp_minmax");
    let inst = Instance::open_dir(&tmp.path).unwrap();
    let eng = Engine::new(inst);
    let mut sess = eng.open_session("master", "sa").unwrap();

    sess.execute_batch(
        "CREATE DATABASE CoreOptDb;
         GO
         USE CoreOptDb;
         CREATE TABLE dbo.DimA (
             Id INT PRIMARY KEY,
             Label NVARCHAR(20) NOT NULL
         );
         CREATE TABLE dbo.DimB (
             Id INT PRIMARY KEY,
             Tag NVARCHAR(20) NOT NULL
         );
         CREATE TABLE dbo.Fact (
             Id INT PRIMARY KEY,
             AId INT NOT NULL,
             BId INT NULL,
             Val INT NOT NULL
         );
         INSERT INTO dbo.DimA VALUES (1, N'A1'), (2, N'A2');
         INSERT INTO dbo.DimB VALUES (10, N'B10');
         INSERT INTO dbo.Fact VALUES
             (100, 1, 10, 50),
             (101, 2, 99, 75),
             (102, 1, NULL, 25);",
    )
    .unwrap();
    sess.execute_batch("UPDATE STATISTICS dbo.DimA WITH FULLSCAN; UPDATE STATISTICS dbo.DimB WITH FULLSCAN; UPDATE STATISTICS dbo.Fact WITH FULLSCAN;")
        .unwrap();

    // 1. Useless LEFT JOIN elimination (`DimB` unreferenced + unique join on `DimB.Id` PK)
    let sp_useless_oj = showplan_text(
        &mut sess,
        "SELECT f.Id, f.Val
         FROM dbo.Fact f
         LEFT JOIN dbo.DimB b ON f.BId = b.Id
         ORDER BY f.Id;",
    );
    assert!(
        !sp_useless_oj.contains("DimB"),
        "expected unreferenced unique LEFT JOIN on DimB to be eliminated:\n{sp_useless_oj}"
    );
    let r_useless_oj = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT f.Id, f.Val
                 FROM dbo.Fact f
                 LEFT JOIN dbo.DimB b ON f.BId = b.Id
                 ORDER BY f.Id;",
            )
            .unwrap(),
    ));
    assert_eq!(r_useless_oj, vec!["100|50", "101|75", "102|25"]);

    // 2. Self-Join Elimination (`Fact f1 INNER JOIN Fact f2 ON f1.Id = f2.Id`)
    let sp_sje = showplan_text(
        &mut sess,
        "SELECT f1.Id, f2.Val
         FROM dbo.Fact f1
         INNER JOIN dbo.Fact f2 ON f1.Id = f2.Id
         ORDER BY f1.Id;",
    );
    let fact_scans = sp_sje.matches("dbo.Fact").count();
    assert_eq!(
        fact_scans, 1,
        "expected Self-Join Elimination to scan dbo.Fact only once, got {fact_scans}:\n{sp_sje}"
    );
    let r_sje = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT f1.Id, f2.Val
                 FROM dbo.Fact f1
                 INNER JOIN dbo.Fact f2 ON f1.Id = f2.Id
                 ORDER BY f1.Id;",
            )
            .unwrap(),
    ));
    assert_eq!(r_sje, vec!["100|50", "101|75", "102|25"]);

    // 3. InnerUnique flag on PK join (`DimA.Id` PK on inner/build side)
    let sp_iu = showplan_text(
        &mut sess,
        "SELECT f.Id, a.Label
         FROM dbo.Fact f
         LEFT JOIN dbo.DimA a ON f.AId = a.Id
         ORDER BY f.Id;",
    );
    assert!(
        sp_iu.contains("InnerUnique"),
        "expected InnerUnique annotation for join onto DimA.Id PK:\n{sp_iu}"
    );
    let r_iu = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT f.Id, a.Label
                 FROM dbo.Fact f
                 LEFT JOIN dbo.DimA a ON f.AId = a.Id
                 ORDER BY f.Id;",
            )
            .unwrap(),
    ));
    assert_eq!(r_iu, vec!["100|A1", "101|A2", "102|A1"]);

    // 4. Mixed Inner + Outer DP join reordering with parity
    let sp_mixed = showplan_text(
        &mut sess,
        "SELECT f.Id, a.Label, b.Tag
         FROM dbo.Fact f
         INNER JOIN dbo.DimA a ON f.AId = a.Id
         LEFT JOIN dbo.DimB b ON f.BId = b.Id
         ORDER BY f.Id;",
    );
    assert!(
        sp_mixed.contains("Left Outer Join") && sp_mixed.contains("Inner Join"),
        "expected both Inner Join and Left Outer Join in mixed DP plan:\n{sp_mixed}"
    );
    let r_mixed = rs_strings(first_rs(
        &sess
            .execute_batch(
                "SELECT f.Id, a.Label, b.Tag
                 FROM dbo.Fact f
                 INNER JOIN dbo.DimA a ON f.AId = a.Id
                 LEFT JOIN dbo.DimB b ON f.BId = b.Id
                 ORDER BY f.Id;",
            )
            .unwrap(),
    ));
    assert_eq!(
        r_mixed,
        vec!["100|A1|B10", "101|A2|NULL", "102|A1|NULL"]
    );

    // 5. MIN/MAX Index Aggregate shortcut (`planagg.c` #9) including empty-table / 0-row NULL semantics
    let sp_minmax = showplan_text(&mut sess, "SELECT MIN(Id), MAX(Id) FROM dbo.Fact;");
    assert!(
        sp_minmax.contains("Index Seek(MinMax"),
        "expected MIN/MAX index shortcut plan:\n{sp_minmax}"
    );
    let r_minmax = rs_strings(first_rs(
        &sess
            .execute_batch("SELECT MIN(Id), MAX(Id) FROM dbo.Fact;")
            .unwrap(),
    ));
    assert_eq!(r_minmax, vec!["100|102"]);

    let r_minmax_empty = rs_strings(first_rs(
        &sess
            .execute_batch("SELECT MIN(Id), MAX(Id) FROM dbo.Fact WHERE Id > 999999;")
            .unwrap(),
    ));
    assert_eq!(
        r_minmax_empty,
        vec!["NULL|NULL"],
        "MIN/MAX on 0 matching rows must return (NULL, NULL)"
    );
}
