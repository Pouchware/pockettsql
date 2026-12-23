use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};
use std::time::Instant;

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<SqlValue>> {
    s.execute_batch(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .into_iter()
        .find_map(|out| match out {
            ExecOutput::ResultSet(rs) => Some(rs.rows),
            _ => None,
        })
        .unwrap()
}

#[test]
fn temporal_join_preserves_seventh_digit() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Samples(id INT PRIMARY KEY, t DATETIME2(7));
        INSERT Samples VALUES (1,'2025-01-01 00:00:00.0000001'),(2,'2025-01-01 00:00:00.0000002'),(3,NULL)").unwrap();
    for hint in [
        "",
        " OPTION (HASH JOIN)",
        " OPTION (MERGE JOIN)",
        " OPTION (LOOP JOIN)",
    ] {
        let sql = format!(
            "SELECT a.id,b.id FROM Samples a JOIN Samples b ON a.t=b.t ORDER BY a.id,b.id{hint}"
        );
        assert_eq!(
            rows(&mut s, &sql),
            vec![vec![I(1), I(1)], vec![I(2), I(2)]],
            "{sql}"
        );
    }
}

#[test]
fn mixed_numeric_join_matches_exact_keys() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Measures(id INT PRIMARY KEY, d DECIMAL(24,4), f FLOAT)")
        .unwrap();
    let n: i32 = std::env::var("PQL_JOIN_ROWS")
        .ok()
        .map(|v| v.parse().unwrap())
        .unwrap_or(128);
    for start in (0..n).step_by(250) {
        let values = (start..n.min(start + 250))
            .map(|i| {
                let f = 9007199254740992i64 + 4 * i64::from(i);
                format!("({i},{},{f})", f + 1)
            })
            .collect::<Vec<_>>()
            .join(",");
        s.execute_batch(&format!("INSERT Measures VALUES {values}"))
            .unwrap();
    }
    let expected: Vec<_> = (0..n)
        .map(|i| vec![SqlValue::Int(i), SqlValue::Int(i)])
        .collect();
    for key in ["a.f=b.f", "a.d=b.f", "a.f=b.d"] {
        for hint in [
            "",
            " OPTION (HASH JOIN)",
            " OPTION (MERGE JOIN)",
            " OPTION (LOOP JOIN)",
        ] {
            let sql = format!(
                "SELECT a.id,b.id FROM Measures a JOIN Measures b ON {key} ORDER BY a.id,b.id{hint}"
            );
            let mut times = Vec::new();
            for _ in 0..if n > 128 { 6 } else { 1 } {
                let start = Instant::now();
                let actual = rows(&mut s, &sql);
                times.push(start.elapsed());
                assert_eq!(actual.len(), expected.len(), "{sql}");
                assert_eq!(actual, expected, "{sql}");
            }
            if times.len() > 1 {
                times.remove(0);
                times.sort();
                eprintln!("{n} {key}{hint} {:?}", times[2]);
            }
        }
    }
}

#[test]
fn offset_keys_compare_utc_ticks_across_epoch() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE Events(id INT PRIMARY KEY, t DATETIMEOFFSET(7));
        INSERT Events VALUES (1,'1969-12-31T23:59:59.9999999+00:00'),
        (2,'1970-01-01T00:59:59.9999999+01:00'),
        (3,'1969-12-31T23:59:59.9999998+00:00'),
        (4,'1969-12-31T23:30:00.0000000-00:30')",
    )
    .unwrap();
    for hint in [
        "",
        " OPTION (HASH JOIN)",
        " OPTION (MERGE JOIN)",
        " OPTION (LOOP JOIN)",
    ] {
        let sql = format!(
            "SELECT a.id,b.id FROM Events a JOIN Events b ON a.t=b.t ORDER BY a.id,b.id{hint}"
        );
        assert_eq!(
            rows(&mut s, &sql),
            vec![
                vec![I(1), I(1)],
                vec![I(1), I(2)],
                vec![I(2), I(1)],
                vec![I(2), I(2)],
                vec![I(3), I(3)],
                vec![I(4), I(4)]
            ],
            "{sql}"
        );
    }
    assert_eq!(
        rows(&mut s, "SELECT COUNT(*) FROM Events GROUP BY t ORDER BY t"),
        vec![vec![I(1)], vec![I(2)], vec![I(1)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM Events ORDER BY t,id"),
        vec![vec![I(3)], vec![I(1)], vec![I(2)], vec![I(4)]]
    );
}

#[test]
fn decimal_alignment_overflow_cannot_match_a_write_target() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE Ledger(id INT PRIMARY KEY, balance DECIMAL(38,0), threshold DECIMAL(38,20));
        INSERT Ledger VALUES
        (1,99999999999999999999999999999999999999,0.00000000000000000001),
        (2,-99999999999999999999999999999999999999,-0.00000000000000000001),
        (3,1,1.00000000000000000000)",
    )
    .unwrap();
    s.execute_batch("DELETE FROM Ledger WHERE balance=threshold")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT id FROM Ledger ORDER BY id"),
        vec![vec![I(1)], vec![I(2)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM Ledger WHERE balance>threshold"),
        vec![vec![I(1)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM Ledger WHERE threshold>balance"),
        vec![vec![I(2)]]
    );
}

#[test]
fn text_join_uses_column_collation() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for (coll, a, b, c) in [
        ("SQL_Latin1_General_CP1_CS_AS", "Ab", "Ab  ", "ab"),
        ("Latin1_General_BIN2", "Ab", "Ab  ", "ab"),
        ("Turkish_CI_AS", "I", "ı ", "i"),
        ("SQL_Latin1_General_CP1_CI_AI", "café", "CAFE ", "caff"),
        ("SQL_Latin1_General_CP1_CI_AS", "Ab", "ab  ", "áB"),
    ] {
        s.execute_batch(&format!(
            "CREATE TABLE Names(id INT PRIMARY KEY, k NVARCHAR(20) COLLATE {coll});
            INSERT Names VALUES (1,N'{a}'),(2,N'{b}'),(3,N'{c}'),(4,NULL)"
        ))
        .unwrap();
        for hint in [
            "",
            " OPTION (HASH JOIN)",
            " OPTION (MERGE JOIN)",
            " OPTION (LOOP JOIN)",
        ] {
            let sql = format!(
                "SELECT a.id,b.id FROM Names a JOIN Names b ON a.k=b.k ORDER BY a.id,b.id{hint}"
            );
            assert_eq!(
                rows(&mut s, &sql),
                vec![
                    vec![I(1), I(1)],
                    vec![I(1), I(2)],
                    vec![I(2), I(1)],
                    vec![I(2), I(2)],
                    vec![I(3), I(3)]
                ],
                "{coll}: {sql}"
            );
        }
        let groups = rows(
            &mut s,
            "SELECT MIN(a.id),COUNT(*) FROM Names a JOIN Names b ON a.id=b.id GROUP BY a.k ORDER BY MIN(a.id) OPTION (HASH JOIN)",
        );
        assert_eq!(
            groups,
            vec![vec![I(1), I(2)], vec![I(3), I(1)], vec![I(4), I(1)]],
            "{coll}"
        );
        let distinct = rows(
            &mut s,
            "SELECT DISTINCT a.k FROM Names a JOIN Names b ON a.id=b.id OPTION (HASH JOIN)",
        );
        assert_eq!(distinct.len(), 3, "{coll}: {distinct:?}");
        s.execute_batch("DROP TABLE Names").unwrap();
    }
}

#[test]
fn conflicting_text_keys_reject_writes_unless_explicitly_collated() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Tokens(id INT PRIMARY KEY, a NVARCHAR(8) COLLATE Turkish_CI_AS,b NVARCHAR(8) COLLATE Latin1_General_BIN2);
        INSERT Tokens VALUES(1,N'I',N'ı'),(2,N'A',N'A')").unwrap();
    for sql in [
        "SELECT a.id FROM Tokens a JOIN Tokens b ON a.a=b.b",
        "SELECT id FROM Tokens WHERE a=b",
        "SELECT id FROM Tokens WHERE a IN (b)",
        "SELECT id FROM Tokens WHERE a BETWEEN b AND b",
        "SELECT CASE a WHEN b THEN 1 ELSE 0 END FROM Tokens",
        "SELECT id FROM Tokens WHERE a LIKE b",
        "UPDATE Tokens SET id=id+10 WHERE a=b",
        "DELETE TOP (1) FROM Tokens WHERE a=b",
        "DELETE FROM Tokens WHERE a=b",
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, 468);
    }
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM Tokens WHERE a=b COLLATE Turkish_CI_AS ORDER BY id"
        )
        .len(),
        2
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM Tokens WHERE a COLLATE Latin1_General_BIN2=b"
        ),
        vec![vec![SqlValue::Int(2)]]
    );
}

#[test]
fn like_respects_text_keys_without_folding_escape_syntax() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for (coll, text, pattern, expected) in [
        ("Turkish_CI_AS", "Işık", "ıŞ%", 1),
        ("Turkish_CI_AS", "Işık", "i%", 0),
        ("SQL_Latin1_General_CP1_CI_AI", "Café", "caFE", 1),
        ("Latin1_General_BIN2", "A", "!A", 1),
        ("Latin1_General_BIN2", "a", "!A", 0),
        ("SQL_Latin1_General_CP1_CS_AS", "A%", "A!%", 1),
        ("SQL_Latin1_General_CP1_CI_AS", "a", "a ", 0),
    ] {
        let sql = format!(
            "SELECT CASE WHEN N'{text}' COLLATE {coll} LIKE N'{pattern}' ESCAPE N'!' THEN 1 ELSE 0 END"
        );
        assert_eq!(
            rows(&mut s, &sql),
            vec![vec![SqlValue::Int(expected)]],
            "{sql}"
        );
    }
}

#[test]
fn projected_collations_survive_renaming_and_membership() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE Words(id INT PRIMARY KEY, tr NVARCHAR(8) COLLATE Turkish_CI_AS);
        INSERT Words VALUES (1,N'I'),(2,N'i'),(3,N'ı')",
    )
    .unwrap();
    for sql in [
        "SELECT id FROM (SELECT id,tr AS token FROM Words) d WHERE token=N'I' ORDER BY id",
        "WITH Names(n,k) AS (SELECT * FROM Words) SELECT n FROM Names WHERE k=N'I' ORDER BY n",
        "SELECT id FROM Words WHERE tr IN (SELECT N'I') ORDER BY id",
        "SELECT id FROM Words WHERE tr IN (SELECT tr FROM Words WHERE id=1) ORDER BY id",
        "SELECT id FROM Words WHERE id <> 2 AND N'I' IN (SELECT tr FROM Words WHERE id=3) ORDER BY id",
        "SELECT id FROM Words w WHERE N'I' IN (SELECT tr FROM Words x WHERE x.id=w.id) ORDER BY id",
        "SELECT id FROM Words w WHERE N'I' = ANY (SELECT tr FROM Words x WHERE x.id=w.id) ORDER BY id",
        "SELECT id FROM Words w WHERE N'I' = ALL (SELECT tr FROM Words x WHERE x.id=w.id) ORDER BY id",
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![I(1)], vec![I(3)]], "{sql}");
    }
    s.execute_batch("DELETE FROM Words WHERE N'I' IN (SELECT tr FROM Words x WHERE x.id=Words.id)")
        .unwrap();
    assert_eq!(rows(&mut s, "SELECT id FROM Words"), vec![vec![I(2)]]);
}

#[test]
fn set_keys_use_the_stronger_collation_on_either_side() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE Words(tr NVARCHAR(8) COLLATE Turkish_CI_AS);
         INSERT Words VALUES (N'ı')",
    )
    .unwrap();
    for (a, b, same) in [
        ("SELECT N'I' AS k", "SELECT tr FROM Words", true),
        ("SELECT N'i' AS k", "SELECT tr FROM Words", false),
        ("SELECT N'I' COLLATE Latin1_General_BIN2 AS k", "SELECT tr FROM Words", false),
    ] {
        for (left, right) in [(a, b), (b, a)] {
            for (op, expected) in [
                ("UNION", if same { 1 } else { 2 }),
                ("INTERSECT", usize::from(same)),
                ("EXCEPT", usize::from(!same)),
                ("UNION ALL", 2),
            ] {
                let sql = format!("{left} {op} {right}");
                assert_eq!(rows(&mut s, &sql).len(), expected, "{sql}");
            }
        }
    }
}

#[test]
fn non_projected_sort_keeps_source_collation() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE SortKeys(id INT PRIMARY KEY, token NVARCHAR(8) COLLATE Latin1_General_BIN2);
         INSERT SortKeys VALUES (1,N'a'),(2,N'Z')",
    )
    .unwrap();
    for sql in [
        "SELECT id FROM SortKeys ORDER BY token",
        "SELECT id FROM SortKeys k ORDER BY k.token",
        "WITH KeysCTE(n,k) AS (SELECT * FROM SortKeys) SELECT n FROM KeysCTE ORDER BY k",
        "SELECT id FROM (SELECT id,token AS k FROM SortKeys) d ORDER BY d.k",
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![I(2)], vec![I(1)]], "{sql}");
    }
    for (sql, first) in [
        ("SELECT TOP 1 id FROM SortKeys ORDER BY token", 2),
        ("SELECT TOP 1 WITH TIES id FROM SortKeys ORDER BY token", 2),
        ("SELECT TOP 1 id FROM SortKeys ORDER BY token DESC", 1),
        ("SELECT TOP 1 id FROM SortKeys ORDER BY token COLLATE SQL_Latin1_General_CP1_CI_AS", 1),
        ("SELECT id FROM SortKeys ORDER BY token OFFSET 1 ROWS FETCH NEXT 1 ROWS ONLY", 1),
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![I(first)]], "{sql}");
    }
}

#[test]
fn text_transforms_preserve_source_keys() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE Transforms(id INT PRIMARY KEY, tr NVARCHAR(8) COLLATE Turkish_CI_AS,
         b NVARCHAR(8) COLLATE Latin1_General_BIN2);
         INSERT Transforms VALUES (1,N'I',N'a'),(2,N'i',N'Z'),(3,N'ı',N'A')",
    ).unwrap();
    for template in [
        "CAST(@ AS NVARCHAR(8))", "CONVERT(NVARCHAR(8),@)", "LEFT(@,1)",
        "SUBSTRING(@,1,1)", "RIGHT(@,1)", "LTRIM(RTRIM(@))", "REVERSE(@)",
    ] {
        let key = template.replace('@', "tr");
        for sql in [
            format!("SELECT id FROM Transforms WHERE {key}=N'I' ORDER BY id"),
            format!("WITH t AS (SELECT id,{key} AS k FROM Transforms) SELECT id FROM t WHERE k=N'I' ORDER BY id"),
            format!("SELECT id FROM Transforms WHERE {key} IN (N'I') ORDER BY id"),
        ] {
            assert_eq!(rows(&mut s, &sql), vec![vec![I(1)], vec![I(3)]], "{sql}");
        }
        let sql = format!("SELECT MIN(id) FROM Transforms GROUP BY {key} ORDER BY MIN(id)");
        assert_eq!(rows(&mut s, &sql), vec![vec![I(1)], vec![I(2)]], "{sql}");
        let sort = template.replace('@', "b");
        let sql = format!("SELECT id FROM Transforms ORDER BY {sort}");
        assert_eq!(rows(&mut s, &sql), vec![vec![I(3)], vec![I(2)], vec![I(1)]], "{sql}");
    }
}

#[test]
fn case_mapping_keeps_turkish_locale_and_spaces() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for coll in ["Turkish_CI_AS", "Turkish_CS_AS"] {
        s.execute_batch(&format!(
            "CREATE TABLE Letters(id INT PRIMARY KEY, k NVARCHAR(16) COLLATE {coll});
             INSERT Letters VALUES (1,N'IıİiŞ '),(2,NULL)"
        )).unwrap();
        for sql in [
            "SELECT UPPER(k), LOWER(k) FROM Letters ORDER BY id",
            "SELECT UPPER(LOWER(k)), LOWER(UPPER(k)) FROM Letters ORDER BY id",
            "WITH t AS (SELECT id,CAST(k AS NVARCHAR(16)) AS v FROM Letters)
             SELECT UPPER(v),LOWER(v) FROM t ORDER BY id",
            "SELECT UPPER(a.k),LOWER(b.k) FROM Letters a JOIN Letters b ON a.id=b.id ORDER BY a.id",
        ] {
            assert_eq!(rows(&mut s, sql), vec![
                vec![SqlValue::String("IIİİŞ ".into()), SqlValue::String("ııiiş ".into())],
                vec![SqlValue::Null, SqlValue::Null],
            ], "{coll} {sql}");
        }
        s.execute_batch("DROP TABLE Letters").unwrap();
    }
}

#[test]
fn charindex_respects_collation_position_and_width() {
    use SqlValue::{BigInt, Int as I, Null};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for (sql, expected) in [
        ("SELECT CHARINDEX(N'a', N'Aa' COLLATE Latin1_General_BIN2)", I(2)),
        ("SELECT CHARINDEX(N'I', N'iı' COLLATE Turkish_CI_AS)", I(2)),
        ("SELECT CHARINDEX(N'e', N'é' COLLATE SQL_Latin1_General_CP1_CI_AI)", I(1)),
        ("SELECT CHARINDEX(N'x', N'😀x' COLLATE Latin1_General_BIN2)", I(3)),
        ("SELECT CHARINDEX(N'x', N'😀x' COLLATE Latin1_General_100_CI_AS_UTF8)", I(2)),
        ("SELECT CHARINDEX(N'a ', N'aa ')", I(2)),
        ("SELECT CHARINDEX(N'aaab', N'aaaaab', 2)", I(3)),
        ("SELECT CHARINDEX(N'x', N'xx', NULL)", Null),
        ("SELECT CHARINDEX(N'x', N'xx', -4)", I(1)),
        ("SELECT CHARINDEX(N'x', CAST(N'xx' AS NVARCHAR(MAX)), CAST(9223372036854775807 AS BIGINT))", BigInt(0)),
        ("SELECT CHARINDEX(N'a', CAST(N'ba' AS NVARCHAR(MAX)))", BigInt(2)),
        ("SELECT CHARINDEX(0xFF, CAST(0x00FF AS VARBINARY(MAX)))", BigInt(2)),
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![expected]], "{sql}");
    }
    assert_eq!(s.execute_batch("SELECT CHARINDEX(N'x', N'xx', CAST(9223372036854775807 AS BIGINT))").unwrap_err().number, 8115);
}

#[test]
fn replace_uses_source_collation_for_writes_and_bounds_expansion() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE RewriteKeys(id INT PRIMARY KEY, tr NVARCHAR(20) COLLATE Turkish_CI_AS,
         bin NVARCHAR(20) COLLATE Latin1_General_BIN2);
         INSERT RewriteKeys VALUES(1,N'Iıiİ ',N'AaaA'),(2,NULL,NULL);
         UPDATE RewriteKeys SET tr=REPLACE(tr,N'I',N'x'),bin=REPLACE(bin,N'a',N'z')",
    ).unwrap();
    let text = |x: &str| SqlValue::String(x.into());
    assert_eq!(rows(&mut s, "SELECT tr,bin FROM RewriteKeys ORDER BY id"), vec![
        vec![text("xxiİ "),text("AzzA")], vec![SqlValue::Null,SqlValue::Null],
    ]);
    for (sql, expected) in [
        ("SELECT REPLACE(N'aaaaa', N'aa', N'X')", "XXa"),
        ("SELECT REPLACE(N'abc', N'', N'X')", "abc"),
        ("SELECT REPLACE(N'café' COLLATE SQL_Latin1_General_CP1_CI_AI,N'E',N'!')", "caf!"),
        ("SELECT REPLACE(N'İi', N'i', NULL)", ""),
    ] {
        let value = if expected.is_empty() { SqlValue::Null } else { text(expected) };
        assert_eq!(rows(&mut s, sql), vec![vec![value]], "{sql}");
    }
    for (ty, size) in [("NVARCHAR(3000)",4000), ("NVARCHAR(MAX)",6000)] {
        let sql = format!("SELECT REPLACE(CAST(REPLICATE(N'a',3000) AS {ty}), N'a', N'bb')");
        assert_eq!(rows(&mut s, &sql), vec![vec![text(&"b".repeat(size))]]);
    }
}

#[test]
fn altered_collation_governs_writes_after_reopen() {
    let dir = std::env::temp_dir().join(format!("pql_alter_coll_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(
            "CREATE TABLE AlterKeys(id INT PRIMARY KEY, k NVARCHAR(10));
             INSERT AlterKeys VALUES (1,N'A'),(2,N'a');
             ALTER TABLE AlterKeys ALTER COLUMN k NVARCHAR(10) COLLATE Latin1_General_BIN2",
        ).unwrap();
        assert_eq!(rows(&mut s, "SELECT id FROM AlterKeys WHERE k=N'a'"), vec![vec![SqlValue::Int(2)]]);
    }
    // Synthesize the old on-disk split between the catalog and declaration.
    {
        let db = rusqlite::Connection::open(dir.join("master.db")).unwrap();
        let changed = db.execute(
            "UPDATE __sys_columns SET collation_name='SQL_Latin1_General_CP1_CI_AS'
             WHERE column_id=2 AND object_id IN
             (SELECT object_id FROM __sys_tables WHERE physical_name COLLATE BINARY='dbo__alterkeys')",
            [],
        ).unwrap();
        assert_eq!(changed, 1);
    }
    drop(Instance::open_dir(&dir).unwrap());
    {
        let db = rusqlite::Connection::open(dir.join("master.db")).unwrap();
        let saved: String = db.query_row(
            "SELECT collation_name FROM __sys_columns WHERE column_id=2 AND object_id IN
             (SELECT object_id FROM __sys_tables WHERE physical_name COLLATE BINARY='dbo__alterkeys')",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(saved, "Latin1_General_BIN2");
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("DELETE FROM AlterKeys WHERE k=N'a'").unwrap();
        assert_eq!(rows(&mut s, "SELECT id FROM AlterKeys"), vec![vec![SqlValue::Int(1)]]);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn computed_keys_inherit_comparison_rules_after_reopen() {
    let dir = std::env::temp_dir().join(format!("pql_computed_coll_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(
            "CREATE TABLE DerivedKeys(id INT PRIMARY KEY, k NVARCHAR(10) COLLATE Latin1_General_BIN2,
                token AS REPLACE(k,N'a',N'x') PERSISTED, pos AS CHARINDEX(N'a',k));
             INSERT DerivedKeys(id,k) VALUES (1,N'Aa'),(2,N'aa');
             CREATE INDEX ix_token ON DerivedKeys(token)",
        ).unwrap();
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        assert_eq!(rows(&mut s, "SELECT token,pos FROM DerivedKeys WHERE id=1"),
            vec![vec![SqlValue::String("Ax".into()), SqlValue::Int(2)]]);
        assert!(rows(&mut s, "SELECT id FROM DerivedKeys WHERE token=N'ax'").is_empty());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ddl_predicates_share_column_comparison_rules() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE Checks(id INT PRIMARY KEY, k NVARCHAR(10) COLLATE Latin1_General_BIN2,
             CONSTRAINT CK_Upper CHECK(k<>N'a'));
         INSERT Checks VALUES(1,N'A');
         ALTER TABLE Checks ADD CONSTRAINT CK_Lower CHECK(k<>N'b');
         INSERT Checks VALUES(2,N'B');
         CREATE TABLE FilterKeys(id INT PRIMARY KEY, group_id INT NOT NULL, k NVARCHAR(10) COLLATE Latin1_General_BIN2);
         CREATE UNIQUE INDEX ix_filter ON FilterKeys(group_id) WHERE k=N'a';
         INSERT FilterKeys VALUES (1,1,N'A'),(2,1,N'a')",
    ).unwrap();
    for sql in ["INSERT Checks VALUES(3,N'a')", "INSERT Checks VALUES(4,N'b')"] {
        assert_eq!(s.execute_batch(sql).unwrap_err().number, 547);
    }
    assert_eq!(s.execute_batch("INSERT FilterKeys VALUES(3,1,N'a')").unwrap_err().number, 2601);
}

#[test]
fn dependent_schema_expressions_block_collation_changes() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for dependency in [
        "ALTER TABLE Dependencies ADD token AS REPLACE(k,N'a',N'x')",
        "ALTER TABLE Dependencies ADD CONSTRAINT CK_k CHECK (k<>N'b')",
        "CREATE UNIQUE INDEX IX_Filter ON Dependencies(id) WHERE k=N'a'",
    ] {
        s.execute_batch("CREATE TABLE Dependencies(id INT NOT NULL, k NVARCHAR(8) COLLATE Latin1_General_BIN2,
            spare NVARCHAR(8), literal AS REPLACE(N'k', N'k', N'spare'));
            INSERT Dependencies(id,k) VALUES(1,N'A'),(2,N'a')").unwrap();
        s.execute_batch(dependency).unwrap();
        let err = s.execute_batch("ALTER TABLE Dependencies ALTER COLUMN k NVARCHAR(8) COLLATE Turkish_CI_AS")
            .expect_err(dependency);
        assert_eq!((err.number, err.clone().caught().number), (5074, 4922), "{dependency}: {err:?}");
        assert_eq!(rows(&mut s, "SELECT id FROM Dependencies WHERE k=N'a'"), vec![vec![SqlValue::Int(2)]]);
        s.execute_batch("ALTER TABLE Dependencies ALTER COLUMN spare NVARCHAR(8) COLLATE Latin1_General_BIN2;
            DROP TABLE Dependencies").unwrap();
    }
}

#[test]
fn explicit_comparison_survives_derived_and_union_projection() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Labels(k NVARCHAR(8) COLLATE SQL_Latin1_General_CP1_CI_AS);
        INSERT Labels VALUES (N'a'),(N'á')").unwrap();
    for sql in [
        "SELECT COUNT(*) FROM Labels l JOIN (SELECT k COLLATE Latin1_General_CI_AI AS k FROM Labels) d ON l.k=d.k",
        "WITH d(k) AS (SELECT k COLLATE Latin1_General_CI_AI FROM Labels)
         SELECT COUNT(*) FROM Labels l JOIN d ON d.k=l.k",
        "SELECT COUNT(*) FROM Labels l JOIN (SELECT N'a' COLLATE Latin1_General_CI_AI AS k
         UNION ALL SELECT N'á' COLLATE Latin1_General_CI_AI) d ON l.k=d.k",
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![SqlValue::Int(4)]], "{sql}");
    }
}

#[test]
fn computed_definitions_survive_reopen_without_becoming_defaults() {
    let dir = std::env::temp_dir().join(format!("pql_definition_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(
            "CREATE TABLE Formulas(k NVARCHAR(10), token AS REPLACE(k,N'a',N'x') PERSISTED);
             ALTER TABLE Formulas ADD pos AS (CHARINDEX(N'a',k))",
        ).unwrap();
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        let values = rows(&mut s, "SELECT definition,CAST(is_persisted AS INT)
            FROM sys.computed_columns WHERE object_id=OBJECT_ID(N'dbo.Formulas') ORDER BY column_id");
        assert_eq!(values, vec![
            vec![SqlValue::String("(replace([k],N'a',N'x'))".into()), SqlValue::Int(1)],
            vec![SqlValue::String("(charindex(N'a',[k]))".into()), SqlValue::Int(0)],
        ]);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn len_and_position_agree_on_supplementary_units() {
    use SqlValue::{BigInt, Int};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for (collation, units) in [
        ("Latin1_General_100_CI_AS", 3),
        ("Latin1_General_100_CI_AS_SC", 2),
        ("Latin1_General_100_CI_AS_SC_UTF8", 2),
    ] {
        let sql = format!("SELECT LEN(N'😀x  ' COLLATE {collation}),
            CHARINDEX(N'x',N'😀x' COLLATE {collation}),
            LEN(CAST(N'😀x  ' AS NVARCHAR(MAX)) COLLATE {collation})");
        assert_eq!(rows(&mut s, &sql), vec![vec![Int(units), Int(units), BigInt(i64::from(units))]], "{sql}");
    }
    assert_eq!(rows(&mut s, "SELECT LEN(0x612020),LEN(CAST(0xFF00 AS VARBINARY(MAX)))"),
        vec![vec![Int(1), BigInt(2)]]);
}

#[test]
fn datalength_uses_declared_storage_and_result_widths() {
    use SqlValue::{BigInt, Int, Null};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Widths(id INT, n NVARCHAR(MAX), a VARCHAR(8),
        u VARCHAR(MAX) COLLATE Latin1_General_100_CI_AS_SC_UTF8, b VARBINARY(MAX));
        INSERT Widths VALUES(1,N'😀x ',N'é',N'é',0x002000),(2,NULL,NULL,NULL,NULL)").unwrap();
    for source in ["Widths w", "Widths w JOIN (SELECT 1 k UNION ALL SELECT 2) d ON w.id=d.k"] {
        let sql = format!("SELECT DATALENGTH(w.id),DATALENGTH(w.n),DATALENGTH(w.a),
            DATALENGTH(w.u),DATALENGTH(w.b) FROM {source} ORDER BY w.id");
        assert_eq!(rows(&mut s, &sql), vec![
            vec![Int(4), BigInt(8), Int(1), BigInt(2), BigInt(3)],
            vec![Int(4), Null, Null, Null, Null],
        ], "{sql}");
    }
}

#[test]
fn substring_preserves_binary_and_text_domains() {
    use SqlValue::{BigInt, Binary, Int, Null, String as S};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    assert_eq!(rows(&mut s, "SELECT SUBSTRING(0xAA00FF,2,2), SUBSTRING(0xFF,2,1),
        DATALENGTH(SUBSTRING('abc',1,2)),DATALENGTH(SUBSTRING(N'abc',1,2)),
        DATALENGTH(SUBSTRING(CAST(0x0102 AS VARBINARY(MAX)),0,2)),SUBSTRING('abc',2,NULL)"),
        vec![vec![Binary(vec![0,255]), Binary(vec![]), Int(2), Int(4), BigInt(1), Null]]);
    assert_eq!(rows(&mut s, "SELECT SUBSTRING(N'😀x' COLLATE Latin1_General_100_CI_AS,3,1),
        SUBSTRING(N'😀x' COLLATE Latin1_General_100_CI_AS_SC,1,1),SUBSTRING('abc',2,1)"),
        vec![vec![S("x".into()), S("😀".into()), S("b".into())]]);
    assert_eq!(s.execute_batch("SELECT SUBSTRING('abc','2',1)").unwrap_err().number, 8116);
    assert_eq!(s.execute_batch("SELECT SUBSTRING('x',1,-1)").unwrap_err().number, 536);
    assert_eq!(s.execute_batch("SELECT SUBSTRING(N'😀' COLLATE Latin1_General_100_CI_AS,1,1)").unwrap_err().number, 40510);
}

#[test]
fn left_right_preserve_units_trailing_spaces_and_ansi_bytes() {
    use SqlValue::{BigInt, Int, String as S};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    assert_eq!(rows(&mut s, "SELECT LEFT(N'😀x' COLLATE Latin1_General_100_CI_AS,2),
        RIGHT(N'a😀 ' COLLATE Latin1_General_100_CI_AS,3),
        RIGHT(N'a😀 ' COLLATE Latin1_General_100_CI_AS_SC,2),
        LEFT(0x804142,2),RIGHT(0x414243,2),DATALENGTH(LEFT('abc',2)),
        DATALENGTH(RIGHT(CAST(N'abc' AS NVARCHAR(MAX)),2)),RIGHT(123,2)"),
        vec![vec![S("😀".into()), S("😀 ".into()), S("😀 ".into()), S("€A".into()),
            S("BC".into()), Int(2), BigInt(4), S("23".into())]]);
    for (func, number) in [("LEFT",536),("RIGHT",536)] {
        assert_eq!(s.execute_batch(&format!("SELECT {func}('abc',-1)")).unwrap_err().number, number);
    }
}

#[test]
fn repeat_limits_apply_to_complete_copies_in_the_result_domain() {
    use SqlValue::{BigInt, Int, Null, String as S};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    assert_eq!(rows(&mut s, "SELECT DATALENGTH(SPACE(2147483647)),
        DATALENGTH(REPLICATE('abc',2147483647)), DATALENGTH(REPLICATE(N'abc',2147483647)),
        DATALENGTH(REPLICATE(N'😀a',5000)), DATALENGTH(REPLICATE(CAST(N'x' AS NVARCHAR(MAX)),100001)),
        REPLICATE(0x4142,2), REPLICATE('x',-1), SPACE(-1), REPLICATE('',2147483647)"),
        vec![vec![Int(8000), Int(7998), Int(7998), Int(7998), BigInt(200002),
            S("ABAB".into()), Null, Null, S(String::new())]]);
    assert_eq!(rows(&mut s, "DECLARE @n INT=9000; SELECT DATALENGTH(REPLICATE('abc',@n)),
        DATALENGTH(SPACE(@n)), REPLICATE('x',NULL),REPLICATE(NULL,5)"),
        vec![vec![Int(7998), Int(8000), Null, Null]]);
    assert_eq!(s.execute_batch("SELECT REPLICATE(CAST(N'abc' AS NVARCHAR(MAX)),2147483647)")
        .unwrap_err().number, 701);
}

#[test]
fn stuff_preserves_domain_and_deletion_boundaries() {
    use SqlValue::{BigInt, Int, Null, String as S};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    assert_eq!(rows(&mut s, "SELECT STUFF(0x414243,2,1,0x44), STUFF('abc',1,3,NULL),
        STUFF('abc',4,0,'x'), STUFF('abc',2,-1,'x'), STUFF('abc',2,99,NULL),
        STUFF(N'😀x' COLLATE Latin1_General_100_CI_AS,3,1,N'z'),
        STUFF(N'😀x' COLLATE Latin1_General_100_CI_AS_SC,2,1,N'z')"),
        vec![vec![S("ADC".into()), S(String::new()), Null, Null, S("a".into()),
            S("😀z".into()), S("😀z".into())]]);
    assert_eq!(rows(&mut s, "SELECT DATALENGTH(STUFF('abc',2,1,'xyz')),
        DATALENGTH(STUFF('abc',2,1,N'xyz')),DATALENGTH(STUFF(REPLICATE('a',8000),1,0,'xx')),
        DATALENGTH(STUFF(REPLICATE(N'a',4000),1,0,N'xx')),
        DATALENGTH(STUFF('abc',1,1,CAST('x' AS VARCHAR(MAX))))"),
        vec![vec![Int(5), Int(10), Int(8000), Int(8000), BigInt(3)]]);
}

#[test]
fn concat_domains_and_null_separators_survive_joins() {
    use SqlValue::{BigInt, Int, String as S};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Pieces(id INT PRIMARY KEY, a VARCHAR(8), b VARCHAR(8));
        INSERT Pieces VALUES(1,'a','b'),(2,NULL,''),(3,NULL,NULL)").unwrap();
    for source in ["Pieces p", "Pieces p JOIN Pieces q ON p.id=q.id"] {
        let sql = format!("SELECT CONCAT_WS(NULL,p.a,p.b),CONCAT_WS('-',p.a,NULL,p.b,'x'),
            DATALENGTH(CONCAT(p.a,p.b)) FROM {source} ORDER BY p.id");
        assert_eq!(rows(&mut s, &sql), vec![
            vec![S("ab".into()), S("a-b-x".into()), Int(2)],
            vec![S("".into()), S("-x".into()), Int(0)],
            vec![S("".into()), S("x".into()), Int(0)],
        ]);
    }
    assert_eq!(rows(&mut s, "SELECT CONCAT(0x4142,'x'), CONCAT(NULL,NULL),
        DATALENGTH(CONCAT(REPLICATE('a',8000),'x')),
        DATALENGTH(CONCAT_WS(',',REPLICATE(N'a',4000),'x')),
        DATALENGTH(CONCAT(CAST('a' AS VARCHAR(MAX)),N'b'))"),
        vec![vec![S("ABx".into()), S("".into()), Int(8000), Int(8000), BigInt(4)]]);
    let args = vec!["'x'"; 254].join(",");
    assert_eq!(rows(&mut s, &format!("SELECT LEN(CONCAT({args}))")), vec![vec![Int(254)]]);
    assert_eq!(s.execute_batch(&format!("SELECT CONCAT({args},'x')")).unwrap_err().number, 189);
    for sql in ["SELECT CONCAT('a')", "SELECT CONCAT_WS('x','a')"] {
        assert_eq!(s.execute_batch(sql).unwrap_err().number, 189);
    }
}

#[test]
fn numeric_functions_retain_exact_values_and_errors_across_joins() {
    use SqlValue::{BigInt, Decimal};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Measures(id INT PRIMARY KEY, a DECIMAL(24,2), b BIGINT);
        INSERT Measures VALUES(1,CAST('-9007199254740993.75' AS DECIMAL(24,2)),CAST('-9223372036854775808' AS BIGINT))").unwrap();
    let dec = |text| Decimal(pockettsql_types::SqlDecimal::parse(text).unwrap());
    assert_eq!(rows(&mut s, "SELECT SIGN(CAST(0.12 AS DECIMAL(2,2))),
        SIGN(CAST(-0.12 AS DECIMAL(38,38))), ROUND(CAST(1.25 AS FLOAT),300)"),
        vec![vec![dec("1.00"),dec("-1.0000000000000000000000000000000000000"),SqlValue::Float(1.25)]]);
    for sql in ["SELECT ROUND(CAST(1.25 AS FLOAT),CAST(4294967296 AS BIGINT))",
        "SELECT ROUND(12.55,1,CAST(4294967296 AS BIGINT))"] {
        assert_eq!(s.execute_batch(sql).unwrap_err().number, 8115);
    }
    for from in ["Measures m", "Measures m JOIN Measures n ON m.id=n.id"] {
        let sql = format!("SELECT ROUND(m.a,0,1),ROUND(m.a,0),ABS(m.a),FLOOR(m.a),CEILING(m.a),
            SIGN(m.a),SIGN(m.b) FROM {from}");
        assert_eq!(rows(&mut s, &sql), vec![vec![
            dec("-9007199254740993.00"), dec("-9007199254740994.00"), dec("9007199254740993.75"),
            dec("-9007199254740994"), dec("-9007199254740993"), dec("-1.00"), BigInt(-1),
        ]], "{sql}");
        for (expr, code) in [("ABS(m.b)",8115),("SQRT(m.a)",3623)] {
            let err = s.execute_batch(&format!("SELECT {expr} FROM {from}")).unwrap_err();
            assert_eq!(err.number, code, "{expr}: {err}");
        }
    }
}

#[test]
fn cast_projection_and_nullable_antijoin_use_bound_domains() {
    use SqlValue::{BigInt, Decimal, Int, Null, String as S};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE CastInputs(id INT PRIMARY KEY, n BIGINT NOT NULL, txt VARCHAR(8) NOT NULL);
        INSERT CastInputs VALUES(1,9007199254740993,'bad'),(2,256,'2')").unwrap();
    for from in ["CastInputs p", "CastInputs p JOIN CastInputs q ON p.id=q.id"] {
        let sql = format!("SELECT CAST(p.n AS DECIMAL(24,2)),TRY_CAST(p.n AS TINYINT),
            TRY_CONVERT(INT,p.txt),CAST(p.txt AS VARCHAR(1)),CONVERT(BIGINT,p.id)
            FROM {from} ORDER BY p.id");
        assert_eq!(rows(&mut s, &sql), vec![
            vec![Decimal(pockettsql_types::SqlDecimal::parse("9007199254740993.00").unwrap()), Null, Null, S("b".into()), BigInt(1)],
            vec![Decimal(pockettsql_types::SqlDecimal::parse("256.00").unwrap()), Null, Int(2), S("2".into()), BigInt(2)],
        ], "{sql}");
        let err = s.execute_batch(&format!("SELECT CAST(p.n AS INT) FROM {from}")).unwrap_err();
        assert_eq!(err.number, 8115);
    }
    assert!(rows(&mut s, "SELECT id FROM CastInputs WHERE id NOT IN
        (SELECT TRY_CAST(txt AS INT) FROM CastInputs)").is_empty());
    assert_eq!(rows(&mut s, "SELECT COUNT(TRY_CAST(txt AS INT)) FROM CastInputs"), vec![vec![Int(1)]]);
}

#[test]
fn binary_conversion_respects_width_style_and_code_page() {
    use SqlValue::{Binary, Null, String as S};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    assert_eq!(rows(&mut s, "SELECT CAST(0x804142 AS VARCHAR(2)),CONVERT(CHAR(4),0x4142),
        CAST(0x410042 AS NVARCHAR(5)),CAST(0x41004200 AS NCHAR(1)),
        CONVERT(VARCHAR(5),0x414243,1),CONVERT(VARCHAR(3),0x414243,2),
        CONVERT(CHAR(6),0x4142,2),CONVERT(VARCHAR(8),0x4142,NULL),
        CAST(CAST(0x80E9 AS VARCHAR(2)) AS VARBINARY(2))"),
        vec![vec![S("€A".into()),S("AB  ".into()),S("AB".into()),S("A".into()),
            S("0x41".into()),S("41".into()),S("4142  ".into()),Null,Binary(vec![0x80,0xE9])]]);
    assert_eq!(rows(&mut s, "SELECT TRY_CONVERT(VARCHAR(8),0x4142,3),CONVERT(VARCHAR(1),0x4142,1)"),
        vec![vec![Null,S(String::new())]]);
    assert_eq!(s.execute_batch("SELECT CONVERT(VARCHAR(8),0x4142,'2')").unwrap_err().number, 8116);
    assert_eq!(s.execute_batch("SELECT CONVERT(VARCHAR(8),0x4142,3)").unwrap_err().number, 9809);
}

#[test]
fn literal_types_and_integer_overflow_do_not_depend_on_join_selection() {
    use SqlValue::{Decimal, Int};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE LiteralKeys(id INT PRIMARY KEY, i INT, b BIGINT);
        INSERT LiteralKeys VALUES(1,2147483647,9223372036854775807)").unwrap();
    let decimal = |s| Decimal(pockettsql_types::SqlDecimal::parse(s).unwrap());
    for from in ["LiteralKeys a", "LiteralKeys a JOIN LiteralKeys b ON a.id=b.id"] {
        let sql = format!("SELECT 2147483648, -2147483648, 9223372036854775807,
            9007199254740993.50, 2147483649/2, 0.0010 FROM {from}");
        assert_eq!(rows(&mut s, &sql), vec![vec![decimal("2147483648"),Int(i32::MIN),
            decimal("9223372036854775807"),decimal("9007199254740993.50"),
            decimal("1073741824.500000"),decimal("0.0010")]], "{sql}");
        for expr in ["a.i+1", "a.b+1", "a.b*a.b", "(a.i+1)-1"] {
            let sql = format!("SELECT {expr} FROM {from}");
            assert_eq!(s.execute_batch(&sql).expect_err(&sql).number, 8115, "{sql}");
        }
    }
}

#[test]
fn decimal_products_round_once_at_the_bound_scale() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let expected = ["0.500000","0.5000000000000","1.234568","-1.234568","1.234567","3.000"]
        .map(|s| SqlValue::Decimal(pockettsql_types::SqlDecimal::parse(s).unwrap()));
    assert_eq!(rows(&mut s, "SELECT 1.00/2, 1.00/CAST(2 AS INT),
        CAST(1.2345675 AS DECIMAL(30,10))*CAST(1 AS DECIMAL(30,10)),
        CAST(-1.2345675 AS DECIMAL(30,10))*CAST(1 AS DECIMAL(30,10)),
        CAST(1.23456749999999999999 AS DECIMAL(38,20))*CAST(1 AS DECIMAL(38,20)),
        CAST(1.50 AS DECIMAL(10,2))*CAST(2.0 AS DECIMAL(10,1))"), vec![expected.to_vec()]);
    let sql = "SELECT CAST(99999999999999999999999999999999 AS DECIMAL(38,6))*CAST(2 AS DECIMAL(38,6))";
    assert_eq!(s.execute_batch(sql).unwrap_err().number, 8115);
}
