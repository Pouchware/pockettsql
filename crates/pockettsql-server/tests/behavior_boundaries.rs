use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlServerVersion, SqlValue};

#[test]
fn unique_nulls_and_integer_overflow() {
    for profile in ["2022", "2025"] {
        let db = Instance::in_memory().unwrap();
        db.set_sql_version(SqlServerVersion::parse_profile(profile).unwrap());
        let engine = Engine::new(db);
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE U (x INT NULL UNIQUE); INSERT U VALUES (NULL), (0);")
            .unwrap();
        s.execute_batch("CREATE TABLE C (x INT, y NVARCHAR(5), UNIQUE(x,y)); INSERT C VALUES(NULL,'A'),(0,'a'),(NULL,'b');").unwrap();
        for (sql, code) in [
            ("INSERT U VALUES (NULL)", 2627),
            ("INSERT U VALUES (1), (NULL)", 2627),
            ("UPDATE C SET y='a' WHERE y='b'", 2627),
            ("SELECT 2147483647 + 1", 8115),
            ("SELECT 50000 * 50000", 8115),
            ("SELECT (2147483647 + 1) - 1", 8115),
            ("SELECT (-2147483647 - 1) / (-1)", 8115),
        ] {
            let error = s.execute_batch(sql).expect_err(sql);
            assert_eq!(error.number, code, "{profile}: {sql} {error:?}");
        }
        let output = s.execute_batch("SELECT COUNT(*) FROM U").unwrap();
        assert!(output.iter().any(
            |o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows[0][0].to_display_string() == "2")
        ));
        let wide = s
            .execute_batch("SELECT CAST(2147483647 AS BIGINT) + 1")
            .unwrap();
        assert!(wide.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows[0][0] == SqlValue::BigInt(2147483648))));
    }
}

#[test]
fn nullable_keys_follow_their_index_lifecycle() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE K (v INT NULL, CONSTRAINT UQ_K UNIQUE(v)); INSERT K VALUES(NULL);",
    )
    .unwrap();
    s.execute_batch("ALTER TABLE K DROP CONSTRAINT UQ_K; INSERT K VALUES(NULL);")
        .unwrap();
    assert_eq!(
        s.execute_batch("CREATE UNIQUE INDEX IX_K ON K(v)")
            .unwrap_err()
            .number,
        1505
    );
    s.execute_batch("CREATE UNIQUE INDEX IX_K ON K(v) WHERE v IS NOT NULL; INSERT K VALUES(NULL); DROP INDEX IX_K ON K;").unwrap();
    s.execute_batch("DELETE FROM K; CREATE UNIQUE INDEX IX_K ON K(v); INSERT K VALUES(NULL);")
        .unwrap();
    assert_eq!(
        s.execute_batch("INSERT K VALUES(NULL)").unwrap_err().number,
        2601
    );
    s.execute_batch("ALTER INDEX IX_K ON K REBUILD").unwrap();
    assert_eq!(
        s.execute_batch("INSERT K VALUES(NULL)").unwrap_err().number,
        2601
    );
    s.execute_batch("DROP INDEX IX_K ON K; INSERT K VALUES(NULL);")
        .unwrap();
}

#[test]
fn another_writer_observes_the_identity_gap_but_not_rolled_back_data() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut a = engine.open_session("master", "sa").unwrap();
    let mut b = engine.open_session("master", "sa").unwrap();
    a.execute_batch(
        "CREATE TABLE Alloc(id INT IDENTITY PRIMARY KEY, val INT); INSERT Alloc(val) VALUES(10)",
    )
    .unwrap();
    b.execute_batch("BEGIN TRAN; INSERT Alloc(val) VALUES(20),(30); ROLLBACK")
        .unwrap();
    let output = a
        .execute_batch("INSERT Alloc(val) VALUES(40); SELECT id,val FROM Alloc ORDER BY id")
        .unwrap();
    let rows = output
        .iter()
        .find_map(|o| match o {
            ExecOutput::ResultSet(rs) => Some(&rs.rows),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        rows,
        &vec![
            vec![SqlValue::Int(1), SqlValue::Int(10)],
            vec![SqlValue::Int(4), SqlValue::Int(40)]
        ]
    );
    b.execute_batch("TRUNCATE TABLE Alloc; INSERT Alloc(val) VALUES(50)")
        .unwrap();
    let after = a.execute_batch("SELECT id FROM Alloc").unwrap();
    assert!(after.iter().any(
        |o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows == vec![vec![SqlValue::Int(1)]])
    ));
}

#[test]
fn disconnect_discards_rows_but_keeps_identity() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut reader = engine.open_session("master", "sa").unwrap();
    reader
        .execute_batch("CREATE TABLE Lost(id INT IDENTITY PRIMARY KEY, v INT)")
        .unwrap();
    {
        let mut writer = engine.open_session("master", "sa").unwrap();
        writer
            .execute_batch("BEGIN TRAN; INSERT Lost(v) VALUES (1),(2)")
            .unwrap();
    }
    let rows = reader
        .execute_batch("INSERT Lost(v) VALUES (3); SELECT id FROM Lost")
        .unwrap();
    assert!(
        rows.iter().any(
            |r| matches!(r, ExecOutput::ResultSet(rs) if rs.rows == vec![vec![SqlValue::Int(3)]])
        ),
        "{rows:?}"
    );
}

#[test]
fn duplicate_key_consumes_generated_identity() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Retry(id INT IDENTITY PRIMARY KEY, v INT UNIQUE)")
        .unwrap();
    let insert = "INSERT Retry(v) VALUES (1)";
    s.execute_batch(insert).unwrap();
    assert_eq!(s.execute_batch(insert).unwrap_err().number, 2627);
    s.execute_batch("BEGIN TRAN").unwrap();
    assert_eq!(s.execute_batch(insert).unwrap_err().number, 2627);
    let rows = s
        .execute_batch("ROLLBACK; INSERT Retry(v) VALUES (2); SELECT id FROM Retry ORDER BY id")
        .unwrap();
    assert!(rows.iter().any(|r| matches!(r, ExecOutput::ResultSet(rs) if rs.rows == vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(4)]])), "{rows:?}");
}

#[test]
fn competing_transaction_retries_after_identity_writer_rolls_back() {
    let db = Instance::in_memory().unwrap();
    let engine = Engine::new(db.clone());
    let mut first = engine.open_session("master", "sa").unwrap();
    first
        .execute_batch("CREATE TABLE Race(id INT IDENTITY PRIMARY KEY, v INT)")
        .unwrap();
    let mut second = Engine::new(db).open_session("master", "sa").unwrap();
    second
        .execute_batch("SET LOCK_TIMEOUT 0; BEGIN TRAN")
        .unwrap();
    first
        .execute_batch("BEGIN TRAN; INSERT Race(v) VALUES (10)")
        .unwrap();
    let error = second
        .execute_batch("INSERT Race(v) VALUES (20)")
        .unwrap_err();
    assert_eq!(error.number, 1222, "{error:?}");
    first.execute_batch("ROLLBACK").unwrap();
    let rows = second
        .execute_batch("INSERT Race(v) VALUES(30); COMMIT; SELECT id,v FROM Race")
        .unwrap();
    assert!(rows.iter().any(|r| matches!(r, ExecOutput::ResultSet(rs) if rs.rows == vec![vec![SqlValue::Int(2),SqlValue::Int(30)]])), "{rows:?}");
}

#[test]
fn empty_insert_select_does_not_copy_the_last_rowid() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE Targets(id INT IDENTITY PRIMARY KEY, v INT); CREATE TABLE Sources(v INT);",
    )
    .unwrap();
    let rows = s.execute_batch("INSERT Targets(v) VALUES (1);
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT Sources VALUES(2),(3);
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT Targets(v) SELECT v FROM Sources WHERE v < 0;
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT Targets(v) VALUES(4);
        INSERT Targets(v) SELECT v FROM Sources WHERE v < 0;
        SELECT CAST(SCOPE_IDENTITY() AS INT);").unwrap();
    let values: Vec<_> = rows.iter().filter_map(|out| match out {
        ExecOutput::ResultSet(rs) => Some(rs.rows[0][0].clone()),
        _ => None,
    }).collect();
    assert_eq!(values, [SqlValue::Int(1), SqlValue::Null, SqlValue::Null, SqlValue::Int(2)]);
}

#[test]
fn aggregate_overflow_reports_8115() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Limits(i INT, b BIGINT); INSERT Limits VALUES(2147483647,9223372036854775807),(1,1)").unwrap();
    for expr in ["AVG(i)", "SUM(i) / 2", "SUM(b)", "AVG(b)"] {
        let sql = format!("SELECT {expr} FROM Limits");
        assert_eq!(s.execute_batch(&sql).unwrap_err().number, 8115, "{sql}");
    }
}

#[test]
fn integer_results_never_wrap_before_an_outer_expression() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for (expr, code) in [
        ("CAST(200 AS TINYINT) + CAST(200 AS TINYINT)", 8115),
        ("CAST(1 AS TINYINT) - CAST(2 AS TINYINT)", 8115),
        ("CAST(30000 AS SMALLINT) * CAST(2 AS SMALLINT)", 8115),
        ("-CAST(-32768 AS SMALLINT)", 8115),
        ("ABS(CAST(-2147483648 AS INT))", 8115),
        ("POWER(2,31)", 232),
        ("ROUND(748.58,-3)", 8115),
        ("ROUND(CAST(9223372036854775807 AS BIGINT),-1)", 8115),
    ] {
        let sql = format!("SELECT CAST(({expr}) AS BIGINT)");
        assert_eq!(s.execute_batch(&sql).unwrap_err().number, code, "{sql}");
    }
}

#[test]
fn rejected_assignments_leave_no_partial_rows() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Dest(t TINYINT, b BIGINT); CREATE TABLE Names(v VARCHAR(10)); INSERT Dest VALUES (7,8)").unwrap();
    for (stmt, number) in [
        ("INSERT Dest SELECT 1,2 UNION ALL SELECT 500,3", 220),
        ("INSERT Dest SELECT 500 AS x, 3 AS x", 220),
        // SQL Server 2022 and 2025, WriteDiagnosticsBigintLiteral.
        ("INSERT Dest VALUES (1, 'bad')", 8114),
        ("UPDATE Dest SET b='bad'", 8114),
        ("INSERT Names VALUES ('bad'),(2)", 245),
    ] {
        let err = s.execute_batch(stmt).unwrap_err();
        assert_eq!(err.number, number, "{stmt}");
        if number == 8114 {
            assert_eq!((err.severity, err.state), (16, 5), "{stmt}");
        }
        let out = s
            .execute_batch("SELECT t,b,(SELECT COUNT(*) FROM Names) FROM Dest")
            .unwrap();
        assert!(out.iter().any(|o|matches!(o,ExecOutput::ResultSet(r) if r.rows==vec![vec![SqlValue::TinyInt(7),SqlValue::BigInt(8),SqlValue::Int(0)]])), "{stmt} {out:?}");
    }
}

#[test]
fn unicode_column_capacity_counts_utf16_units() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE Widths(v NVARCHAR(2), f NCHAR(3)); INSERT Widths VALUES(N'😀',N'😀')",
    )
    .unwrap();
    assert_eq!(
        s.execute_batch("INSERT Widths VALUES(N'😀a', NULL)")
            .unwrap_err()
            .number,
        2628
    );
    let out = s.execute_batch("SELECT v,f FROM Widths").unwrap();
    assert!(out.iter().any(|o|matches!(o,ExecOutput::ResultSet(r) if r.rows==vec![vec![SqlValue::String("😀".into()),SqlValue::String("😀 ".into())]])), "{out:?}");
}

#[test]
fn transaction_checks_writes_at_statement_time() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch(
        "CREATE TABLE Timely(i TINYINT); INSERT Timely VALUES(7);
        CREATE TABLE UniqueValue(i INT UNIQUE); INSERT UniqueValue VALUES(1)",
    )
    .unwrap();
    for (stmt, expected) in [
        ("INSERT Timely VALUES(500)", 220),
        ("UPDATE Timely SET i=500", 220),
        ("UPDATE Timely SET i=i+500", 220),
        ("INSERT UniqueValue VALUES(1)", 2627),
    ] {
        s.execute_batch("BEGIN TRAN").unwrap();
        assert_eq!(
            s.execute_batch(stmt).unwrap_err().number,
            expected,
            "{stmt}"
        );
        s.execute_batch("ROLLBACK").unwrap();
    }
}

#[test]
fn nested_commit_preserves_explicit_savepoints() {
    for table in ["Marks(v INT)", "Marks(v INT PRIMARY KEY)"] {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(&format!("CREATE TABLE {table}; BEGIN TRAN; INSERT Marks VALUES(1); BEGIN TRAN; SAVE TRAN sp_1; INSERT Marks VALUES(2); COMMIT; ROLLBACK TRAN sp_1; COMMIT")).unwrap();
        let out = s.execute_batch("SELECT v FROM Marks").unwrap();
        assert!(
            out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r)
            if r.rows == vec![vec![SqlValue::Int(1)]])),
            "{table} {out:?}"
        );
    }
}

#[test]
fn computed_decimal_keys_are_numeric() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for order in ["d", "1", "CAST(v AS DECIMAL(20,4))"] {
        let sql = format!(
            "SELECT CAST(v AS DECIMAL(20,4)) AS d,
            CAST(MAX(CAST(v AS DECIMAL(20,4))) OVER () AS INT) AS biggest,
            ROW_NUMBER() OVER (ORDER BY CAST(v AS DECIMAL(20,4))) AS rn
            FROM (VALUES(2),(10),(-3),(-20)) a(v) ORDER BY {order}"
        );
        let out = s.execute_batch(&sql).unwrap();
        let rows = out
            .iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(&r.rows),
                _ => None,
            })
            .unwrap();
        assert_eq!(rows.len(), 4);
        for ((rank, expected), row) in (1..).zip([-20, -3, 2, 10]).zip(rows) {
            assert_eq!(row[0].as_i64().unwrap(), Some(expected), "{order} {rows:?}");
            assert_eq!(row[1], SqlValue::Int(10));
            assert_eq!(row[2], SqlValue::BigInt(rank));
        }
    }
}

#[test]
fn failed_storage_change_keeps_session_on_original_database() {
    let dir =
        std::env::temp_dir().join(format!("pockettsql_storage_failure_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let result = {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(
            "CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'TestOnly42!';
            CREATE CERTIFICATE LocalCert WITH SUBJECT = 'test';
            CREATE DATABASE TargetDb",
        )
        .unwrap();
        s.execute_batch("USE TargetDb; CREATE TABLE Marker(k INT); INSERT Marker VALUES(17);
            CREATE DATABASE ENCRYPTION KEY WITH ALGORITHM = AES_256 ENCRYPTION BY SERVER CERTIFICATE LocalCert").unwrap();
        let err = s
            .execute_batch("ALTER DATABASE TargetDb SET ENCRYPTION ON")
            .unwrap_err();
        assert_eq!(err.number, 33111);
        for db in ["TargetDb", "master"] {
            let state = engine.open_session(db, "sa").unwrap()
                .execute_batch("SELECT encryption_state FROM sys.dm_database_encryption_keys WHERE database_id=DB_ID(N'TargetDb')").unwrap();
            assert!(
                state.iter().any(|o| matches!(o, ExecOutput::ResultSet(r)
                if r.rows == vec![vec![SqlValue::Int(1)]])),
                "{db}: {state:?}"
            );
        }
        s.execute_batch("SELECT k FROM Marker")
    };
    std::fs::remove_dir_all(dir).unwrap();
    let out = result.unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r)
        if r.rows == vec![vec![SqlValue::Int(17)]])));
}

#[test]
fn first_write_with_output_is_rolled_back() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Changes(k INT PRIMARY KEY, v INT); INSERT Changes VALUES(1,42)")
        .unwrap();
    for stmt in [
        "UPDATE Changes SET v=50 OUTPUT inserted.v WHERE k=1",
        "INSERT Changes OUTPUT inserted.v VALUES(2,100)",
        "DELETE Changes OUTPUT deleted.v WHERE k=1",
    ] {
        s.execute_batch("BEGIN TRAN").unwrap();
        let result = s.execute_batch(stmt).unwrap();
        assert!(
            result
                .iter()
                .any(|o| matches!(o,ExecOutput::ResultSet(r) if r.rows.len()==1))
        );
        s.execute_batch("ROLLBACK").unwrap();
        let out = s.execute_batch("SELECT v FROM Changes").unwrap();
        assert!(
            out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r)
            if r.rows == vec![vec![SqlValue::Int(42)]])),
            "{stmt}: {out:?}"
        );
    }
}

#[test]
fn output_destination_failure_reverts_both_tables() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE SourceRows(k INT); CREATE TABLE DestRows(k INT PRIMARY KEY); INSERT DestRows VALUES(2)").unwrap();
    let error = s
        .execute_batch("INSERT SourceRows OUTPUT inserted.k INTO DestRows(k) VALUES(1),(2)")
        .unwrap_err();
    assert_eq!(error.number, 2627);
    let out = s
        .execute_batch("SELECT (SELECT COUNT(*) FROM SourceRows), (SELECT COUNT(*) FROM DestRows)")
        .unwrap();
    assert!(out.iter().any(|o|matches!(o,ExecOutput::ResultSet(r) if r.rows==vec![vec![SqlValue::Int(0),SqlValue::Int(1)]])), "{out:?}");
}

#[test]
fn engines_sharing_an_instance_cannot_share_lock_ownership() {
    let db = Instance::in_memory().unwrap();
    let mut a = Engine::new(db.clone())
        .open_session("master", "sa")
        .unwrap();
    let mut b = Engine::new(db).open_session("master", "sa").unwrap();
    a.execute_batch(
        "CREATE TABLE SharedRows(k INT PRIMARY KEY, v INT); INSERT SharedRows VALUES(1,0),(2,0)",
    )
    .unwrap();
    b.execute_batch("SET LOCK_TIMEOUT 0").unwrap();
    a.execute_batch("BEGIN TRAN; UPDATE SharedRows SET v=7 WHERE k=1")
        .unwrap();
    for sql in [
        "UPDATE SharedRows SET v=8 WHERE k=1",
        "DELETE FROM SharedRows",
    ] {
        assert_eq!(b.execute_batch(sql).unwrap_err().number, 1222);
    }
    b.execute_batch("UPDATE SharedRows SET v=9 WHERE k=2")
        .unwrap();
    a.execute_batch("COMMIT").unwrap();
    let out = b
        .execute_batch("SELECT v FROM SharedRows ORDER BY k")
        .unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r)
        if r.rows == vec![vec![SqlValue::Int(7)],vec![SqlValue::Int(9)]])));
}

#[test]
fn schema_changes_preserve_rows_and_keys_and_a_failed_one_rolls_back() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE R (id INT PRIMARY KEY, a INT, b INT, CONSTRAINT uq_r UNIQUE(a));
        CREATE TABLE R__pockettsql_rebuild (v INT);
        INSERT R__pockettsql_rebuild VALUES(999);
        INSERT R VALUES(41,1,10),(83,2,20);
        CREATE UNIQUE INDEX ix_b ON R(b);
        ALTER TABLE R DROP CONSTRAINT uq_r;
        INSERT R VALUES(101,1,30);").unwrap();
    let out = s.execute_batch("SELECT id FROM R ORDER BY id; SELECT v FROM R__pockettsql_rebuild;").unwrap();
    let rows: Vec<_> = out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(rs) => Some(&rs.rows),
        _ => None,
    }).collect();
    assert_eq!(*rows[0], vec![vec![SqlValue::Int(41)],vec![SqlValue::Int(83)],vec![SqlValue::Int(101)]]);
    assert_eq!(rows[1][0][0], SqlValue::Int(999));
    s.execute_batch("BEGIN TRAN; INSERT R VALUES(111,3,40);").unwrap();
    let blocked = s.execute_batch("ALTER TABLE R DROP COLUMN a, b").unwrap_err();
    assert_eq!((blocked.number, blocked.caught().number), (5074, 4922));
    // Measured on SQL Server 2022: the error rolls the transaction back, and the columns stay.
    assert_eq!(s.trancount(), 0);
    let out = s.execute_batch("SELECT COUNT(a), COUNT(b) FROM R").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows == [[SqlValue::Int(3), SqlValue::Int(3)]])));
    s.execute_batch("ALTER TABLE R DROP COLUMN IF EXISTS missing;").unwrap();
    assert_eq!(s.execute_batch("ALTER TABLE R DROP COLUMN missing").unwrap_err().number, 4924);
    assert_eq!(s.execute_batch("INSERT R VALUES(121,4,10)").unwrap_err().number, 2601);
}

#[test]
fn unique_keys_cover_temp_storage_and_failed_rebuilds() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for table in ["#temp", "@local"] {
        let ddl = if table == "#temp" { "CREATE TABLE #temp" } else { "DECLARE @local TABLE" };
        for (keys, vals) in [
            ("a INT UNIQUE", "NULL"),
            ("a INT,b INT, UNIQUE(a,b)", "NULL,1"),
            ("a INT,b INT, UNIQUE(a,b)", "2,3"),
            ("a INT, PRIMARY KEY(a)", "1"),
        ] {
            let sql = format!("{ddl} ({keys}); INSERT {table} VALUES ({vals}); INSERT {table} VALUES ({vals});");
            assert_eq!(s.execute_batch(&sql).expect_err(&sql).number, 2627, "{sql}");
            if table == "#temp" {
                s.execute_batch("DROP TABLE #temp").unwrap();
            }
        }
    }
    s.execute_batch("CREATE TABLE #i (a INT); CREATE UNIQUE INDEX ix ON #i(a); INSERT #i VALUES(NULL);").unwrap();
    assert_eq!(s.execute_batch("INSERT #i VALUES(NULL)").unwrap_err().number, 2601);
    s.execute_batch("DROP INDEX ix ON #i; INSERT #i VALUES(NULL);").unwrap();

    s.execute_batch("CREATE TABLE rebuilds (a INT); CREATE UNIQUE INDEX ix ON rebuilds(a);
        ALTER INDEX ix ON rebuilds DISABLE; INSERT rebuilds VALUES (NULL),(NULL);").unwrap();
    assert_eq!(s.execute_batch("ALTER INDEX ix ON rebuilds REBUILD").unwrap_err().number, 1505);
    // A failed rebuild must not leave the ordinary unique index active.
    s.execute_batch("INSERT rebuilds VALUES (7),(7); DELETE FROM rebuilds;
        ALTER INDEX ix ON rebuilds REBUILD; INSERT rebuilds VALUES (NULL);").unwrap();
    assert_eq!(s.execute_batch("INSERT rebuilds VALUES(NULL)").unwrap_err().number, 2601);
}

#[test]
fn composite_primary_keys_reject_null_in_each_component() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for ddl in ["CREATE TABLE P", "CREATE TABLE #P", "DECLARE @P TABLE"] {
        let name = ddl.split_whitespace().nth(if ddl.starts_with("DECLARE") { 1 } else { 2 }).unwrap();
        for values in ["NULL,1", "2,NULL"] {
            let sql = format!("{ddl} (a INT, b INT, PRIMARY KEY(a,b)); INSERT {name} VALUES({values});");
            assert_eq!(s.execute_batch(&sql).expect_err(&sql).number, 515, "{sql}");
            if !name.starts_with('@') {
                s.execute_batch(&format!("DROP TABLE {name}")).unwrap();
            }
        }
    }
    assert_eq!(s.execute_batch("CREATE TABLE BadPK(a INT PRIMARY KEY, b INT PRIMARY KEY)").unwrap_err().number, 8110);
    s.execute_batch("CREATE TABLE BadPK(a INT PRIMARY KEY)").unwrap();
}

#[test]
fn index_and_constraint_names_are_not_interchangeable() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Kinds (id INT PRIMARY KEY, a INT CONSTRAINT uq_a UNIQUE, b INT);
        CREATE UNIQUE INDEX ix_b ON Kinds(b); INSERT Kinds VALUES (1,2,3);").unwrap();
    for (sql, code) in [
        ("ALTER TABLE Kinds DROP CONSTRAINT ix_b", 3728),
        ("DROP INDEX uq_a ON Kinds", 3723),
        ("DROP INDEX missing ON Kinds", 3701),
        ("INSERT Kinds VALUES (2,2,4)", 2627),
        ("INSERT Kinds VALUES (2,4,3)", 2601),
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, code, "{sql}");
    }
    s.execute_batch("DROP INDEX IF EXISTS missing ON Kinds;
        ALTER TABLE Kinds DROP CONSTRAINT IF EXISTS missing;
        ALTER TABLE Kinds DROP CONSTRAINT uq_a; INSERT Kinds VALUES (2,2,4);").unwrap();
    assert_eq!(s.execute_batch("INSERT Kinds VALUES(3,5,3)").unwrap_err().number, 2601);
}

#[test]
fn foreign_keys_bind_real_column_ids_and_primary_key_order() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE ParentKey (a INT, b INT, PRIMARY KEY(b,a));
        INSERT ParentKey VALUES (11,22);
        CREATE TABLE ChildKey (id INT, gone INT, [left,key] INT, y INT);
        ALTER TABLE ChildKey DROP COLUMN gone;
        INSERT ChildKey VALUES(1,22,11);
        ALTER TABLE ChildKey ADD CONSTRAINT fk_pair FOREIGN KEY([left,key],y) REFERENCES ParentKey;").unwrap();
    let out = s.execute_batch("SELECT parent_column_id,referenced_column_id FROM sys.foreign_key_columns
        WHERE parent_object_id=OBJECT_ID('dbo.ChildKey') ORDER BY constraint_column_id").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows == [
        vec![SqlValue::Int(3), SqlValue::Int(2)],vec![SqlValue::Int(4), SqlValue::Int(1)]
    ])), "{out:?}");
    for sql in [
        "ALTER TABLE ChildKey ADD FOREIGN KEY (bad) REFERENCES ParentKey(a)",
        "ALTER TABLE ChildKey ADD FOREIGN KEY (id) REFERENCES ParentKey(bad)",
        "ALTER TABLE ChildKey ADD FOREIGN KEY (id) REFERENCES ParentKey",
        "ALTER TABLE ChildKey ADD FOREIGN KEY (id) REFERENCES Absent(id)",
    ] {
        s.execute_batch(sql).expect_err(sql);
    }
}

#[test]
fn added_constraints_govern_future_writes_and_cascades() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Orders (id INT PRIMARY KEY);
        CREATE TABLE Lines (id INT PRIMARY KEY, order_id INT, qty INT);
        INSERT Orders VALUES(7); INSERT Lines VALUES (11,7,-1);
        ALTER TABLE Lines WITH NOCHECK ADD CONSTRAINT positive CHECK (qty > 0);
        INSERT Lines VALUES(12,7,NULL);").unwrap();
    assert_eq!(s.execute_batch("INSERT Lines VALUES(13,7,-2)").unwrap_err().number, 547);
    s.execute_batch("UPDATE Lines SET qty=2 WHERE id=11;
        ALTER TABLE Lines ADD CONSTRAINT parent_order FOREIGN KEY(order_id) REFERENCES Orders(id) ON DELETE CASCADE;").unwrap();
    for sql in ["INSERT Lines VALUES(13,8,2)", "UPDATE Lines SET order_id=8", "UPDATE Lines SET qty=0"] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, 547, "{sql}");
    }
    let out = s.execute_batch("DELETE FROM Orders; SELECT COUNT(*) FROM Lines;").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows[0][0] == SqlValue::Int(0))));
    s.execute_batch("ALTER TABLE Lines DROP CONSTRAINT parent_order;
        ALTER TABLE Lines DROP CONSTRAINT positive; INSERT Lines VALUES(13,8,-2);").unwrap();
}

#[test]
fn dropping_a_referenced_table_never_cascades_to_children() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE MasterRow(id INT PRIMARY KEY);
        CREATE TABLE DetailRow(id INT, CONSTRAINT child_fk FOREIGN KEY(id) REFERENCES MasterRow(id) ON DELETE CASCADE);").unwrap();
    let drop_sql = "DROP TABLE IF EXISTS MasterRow";
    assert_eq!(s.execute_batch(drop_sql).unwrap_err().number, 3726);
    s.execute_batch("INSERT MasterRow VALUES(7); INSERT DetailRow VALUES(7);").unwrap();
    assert_eq!(s.execute_batch(drop_sql).unwrap_err().number, 3726);
    let out = s.execute_batch("SELECT id FROM DetailRow").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows == [vec![SqlValue::Int(7)]])));
    s.execute_batch("DROP TABLE DetailRow; DROP TABLE MasterRow;").unwrap();
}

#[test]
fn disabled_fk_cannot_suspend_other_writes_or_leak_into_transaction() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE GuardParent(id INT PRIMARY KEY);
        CREATE TABLE SoftChild(id INT CONSTRAINT fk_soft REFERENCES GuardParent(id));
        CREATE TABLE HardChild(id INT REFERENCES GuardParent(id));
        INSERT GuardParent VALUES (1); INSERT HardChild VALUES (1);
        ALTER TABLE SoftChild NOCHECK CONSTRAINT fk_soft;").unwrap();
    s.execute_batch("DELETE FROM GuardParent WHERE id=1").unwrap_err();
    s.execute_batch("BEGIN TRAN").unwrap();
    s.execute_batch("INSERT SoftChild VALUES (8)").unwrap();
    assert_eq!(s.execute_batch("INSERT HardChild VALUES (9)").unwrap_err().number, 547);
    s.execute_batch("ROLLBACK; INSERT SoftChild VALUES(8);").unwrap();
    assert_eq!(s.execute_batch("INSERT HardChild VALUES (9)").unwrap_err().number, 547);
}

#[test]
fn foreign_key_requires_an_exact_unfiltered_candidate_key() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Targets (id INT PRIMARY KEY, a INT, b INT, tag INT);
        CREATE INDEX ordinary ON Targets(a);
        CREATE UNIQUE INDEX partial_key ON Targets(a) WHERE a IS NOT NULL;
        CREATE UNIQUE INDEX pair_key ON Targets(a,b) INCLUDE(tag);
        CREATE UNIQUE INDEX inactive ON Targets(tag);
        ALTER INDEX inactive ON Targets DISABLE;").unwrap();
    for (cols, target) in [("x", "a"), ("x", "tag"), ("x,y", "b,a"), ("x,y,z", "a,b,tag")] {
        let sql = format!("CREATE TABLE InvalidRef(x INT,y INT,z INT, FOREIGN KEY({cols}) REFERENCES Targets({target}))");
        assert_eq!(s.execute_batch(&sql).expect_err(&sql).number, 1776, "{sql}");
    }
    s.execute_batch("CREATE TABLE ValidRef(x INT,y INT);
        ALTER TABLE ValidRef ADD CONSTRAINT bound_pair FOREIGN KEY(x,y) REFERENCES Targets(a,b);").unwrap();
    let out = s.execute_batch("SELECT i.name FROM sys.foreign_keys f JOIN sys.indexes i
        ON i.object_id=f.referenced_object_id AND i.index_id=f.key_index_id WHERE f.name='bound_pair';
        SELECT UNIQUE_CONSTRAINT_NAME FROM INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_NAME='bound_pair';").unwrap();
    let names: Vec<_> = out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(rs) => Some(rs.rows[0][0].clone()),
        _ => None,
    }).collect();
    assert_eq!(names, vec![SqlValue::String("pair_key".into()); 2]);
}

#[test]
fn referenced_index_identity_survives_reopen_and_blocks_destructive_ddl() {
    let dir = std::env::temp_dir().join(format!("pql_fk_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE P (id INT PRIMARY KEY, a INT, b INT CONSTRAINT uq_b UNIQUE);
            CREATE UNIQUE INDEX ix_a ON P(a);
            CREATE TABLE C (a INT REFERENCES P(a), b INT REFERENCES P(b));
            CREATE UNIQUE INDEX duplicate_a ON P(a);").unwrap();
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("DROP INDEX duplicate_a ON P; INSERT P VALUES(1,2,3);").unwrap();
        for (sql, number) in [("DROP INDEX ix_a ON P", 3723), ("ALTER TABLE P DROP CONSTRAINT uq_b", 3725)] {
            assert_eq!(s.execute_batch(sql).expect_err(sql).number, number, "{sql}");
            s.execute_batch("SELECT id FROM P").unwrap();
        }
        // The server disables the references instead of refusing. A rollback restores them.
        for sql in ["ALTER INDEX ix_a ON P DISABLE", "ALTER INDEX ALL ON P DISABLE"] {
            let out = s.execute_batch(&format!("BEGIN TRAN; {sql}; ROLLBACK")).unwrap();
            assert!(out.iter().any(|o| matches!(o, ExecOutput::Message(m) if m.number == 1992)), "{sql}");
        }
        s.execute_batch("INSERT C VALUES(2,3)").unwrap();
        assert_eq!(s.execute_batch("INSERT C VALUES(4,3)").unwrap_err().number, 547);
        s.execute_batch("DROP TABLE C; DROP INDEX ix_a ON P; ALTER TABLE P DROP CONSTRAINT uq_b").unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn driver_key_metadata_uses_ordinals_owner_and_odbc_rules() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE SCHEMA sales;
        GO
        CREATE TABLE P(a INT,b INT,c INT CONSTRAINT uc UNIQUE,
        CONSTRAINT pk_rev PRIMARY KEY(b,a));
        CREATE TABLE C(x INT REFERENCES P(c) ON DELETE CASCADE);
        CREATE TABLE sales.C(x INT REFERENCES P(c) ON UPDATE CASCADE);").unwrap();
    let mut fetch = |sql: &str| s.execute_batch(sql).unwrap().into_iter().find_map(|o| match o {
        ExecOutput::ResultSet(rs) => Some(rs.rows),
        _ => None,
    }).unwrap();
    let pk = fetch("EXEC sp_pkeys @table_name=N'P'");
    assert_eq!(pk.len(), 2);
    assert_eq!(pk[0][3], SqlValue::String("b".into()));
    assert_eq!(pk[1][3], SqlValue::String("a".into()));
    for (owner, update, delete) in [("dbo",1,0), ("sales",0,1)] {
        let fk = fetch(&format!("EXEC sp_fkeys @fktable_name=N'C', @fktable_owner=N'{owner}'"));
        assert_eq!(fk.len(), 1);
        assert_eq!(fk[0][5], SqlValue::String(owner.into()));
        assert_eq!(fk[0][9], SqlValue::SmallInt(update));
        assert_eq!(fk[0][10], SqlValue::SmallInt(delete));
        assert_eq!(fk[0][12], SqlValue::String("uc".into()));
    }
}

#[test]
fn dropping_inline_constraints_preserves_other_rules_on_the_same_column() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE P1(id INT PRIMARY KEY);
        CREATE TABLE P2(id INT PRIMARY KEY);
        INSERT P2 VALUES(2),(-1);
        CREATE TABLE ChildRules(x INT CONSTRAINT valid_x CHECK(x>0) CONSTRAINT first_fk REFERENCES P1(id),
            FOREIGN KEY(x) REFERENCES P2(id));
        ALTER TABLE ChildRules DROP CONSTRAINT first_fk;
        INSERT ChildRules VALUES(2);").unwrap();
    for value in [-1, 3] {
        assert_eq!(s.execute_batch(&format!("INSERT ChildRules VALUES({value})")).unwrap_err().number, 547);
    }
    s.execute_batch("ALTER TABLE ChildRules DROP CONSTRAINT valid_x;
        INSERT ChildRules VALUES(-1);
        DECLARE @drop NVARCHAR(300) = (SELECT N'ALTER TABLE ChildRules DROP CONSTRAINT ' + QUOTENAME(name)
            FROM sys.foreign_keys WHERE parent_object_id = OBJECT_ID('ChildRules') AND is_system_named = 1);
        EXEC (@drop);
        INSERT ChildRules VALUES(3);").unwrap();
}

#[test]
fn added_column_constraints_bind_after_column_creation_and_rollback_together() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE RootKeys(id INT PRIMARY KEY);
        INSERT RootKeys VALUES(-1),(1);
        CREATE TABLE Leaves(id INT);
        INSERT Leaves VALUES(10);").unwrap();
    assert!(s.execute_batch("ALTER TABLE Leaves ADD x INT CONSTRAINT good_x CHECK(x>0)
        CONSTRAINT bad_parent REFERENCES MissingKeys(id)").is_err());
    s.execute_batch("ALTER TABLE Leaves ADD x INT CONSTRAINT good_x CHECK(x>0)
        CONSTRAINT parent_x REFERENCES RootKeys(id);").unwrap();
    s.execute_batch("UPDATE Leaves SET x=1").unwrap();
    for value in [-1, 2] {
        assert_eq!(s.execute_batch(&format!("UPDATE Leaves SET x={value}")).unwrap_err().number, 547);
    }
    s.execute_batch("ALTER TABLE Leaves DROP CONSTRAINT good_x;
        UPDATE Leaves SET x=-1;
        ALTER TABLE Leaves DROP CONSTRAINT parent_x;
        UPDATE Leaves SET x=2;").unwrap();
}

#[test]
fn custom_identity_checks_only_allocated_rows_in_every_source() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE LastId(id BIGINT IDENTITY(9223372036854775806,1) PRIMARY KEY, v INT);
        INSERT LastId(v) VALUES(1),(2);
        INSERT LastId(v) SELECT v FROM LastId WHERE 1=0;").unwrap();
    for source in ["DEFAULT VALUES", "(v) VALUES(3)", "(v) SELECT v FROM LastId"] {
        let sql = format!("INSERT LastId {source}");
        assert_eq!(s.execute_batch(&sql).expect_err(&sql).number, 8115, "{sql}");
    }
    s.execute_batch("CREATE TABLE DescendingId(id SMALLINT IDENTITY(-32767,-1), v INT);
        INSERT DescendingId(v) VALUES(1),(2);").unwrap();
    assert_eq!(s.execute_batch("INSERT DescendingId(v) SELECT 3").unwrap_err().number, 8115);
    s.execute_batch("CREATE TABLE ExactId(id DECIMAL(3,0) IDENTITY(997,2), v INT);
        INSERT ExactId(v) VALUES(1);
        INSERT ExactId(v) SELECT 2;").unwrap();
    assert_eq!(s.execute_batch("INSERT ExactId DEFAULT VALUES").unwrap_err().number, 8115);
    s.execute_batch("CREATE TABLE NarrowId(id TINYINT IDENTITY(254,1), v INT);
        CREATE TABLE TwoRows(v INT);
        INSERT TwoRows VALUES(1),(2);").unwrap();
    for source in ["VALUES(1),(2),(3)", "SELECT v FROM TwoRows UNION ALL SELECT 3"] {
        let sql = format!("INSERT NarrowId(v) {source}");
        assert_eq!(s.execute_batch(&sql).expect_err(&sql).number, 8115, "{sql}");
    }
    // The failed rows have used the values up to the limit.
    assert_eq!(s.execute_batch("INSERT NarrowId(v) SELECT v FROM TwoRows").unwrap_err().number, 8115);
    s.execute_batch("IF IDENT_CURRENT('NarrowId') <> 255 THROW 50000, 'unexpected', 1;").unwrap();
    assert_eq!(s.execute_batch("INSERT NarrowId DEFAULT VALUES").unwrap_err().number, 8115);
}

#[test]
fn a_sequence_repeats_no_value_after_a_restart() {
    let dir = std::env::temp_dir().join(format!("pql_sequence_restart_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let next = |s: &mut pockettsql_engine::Session| -> i32 {
        s.execute_batch("INSERT Numbered(v) VALUES(1);").unwrap();
        s.execute_batch("DECLARE @last INT = (SELECT MAX(n) FROM Numbered);
            IF (SELECT COUNT(*) FROM Numbered) <> (SELECT COUNT(DISTINCT n) FROM Numbered) THROW 50000, 'repeated', 1;
            RAISERROR('last', 16, 1) WITH SETERROR;").unwrap_err().number
    };
    // An unclean stop can skip values, but it repeats none.
    for clean in [false, true, false] {
        let instance = Instance::open_dir(&dir).unwrap();
        let engine = Engine::new(instance.clone());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("IF OBJECT_ID('Numbered') IS NULL BEGIN
                CREATE SEQUENCE Numbers AS INT START WITH 10;
                CREATE TABLE Numbered(n INT NOT NULL DEFAULT(NEXT VALUE FOR Numbers), v INT);
            END;").unwrap();
        for _ in 0..70 {
            assert_eq!(next(&mut s), 50000);
        }
        s.execute_batch("BEGIN TRAN; INSERT Numbered(v) SELECT TOP 40 v FROM Numbered; COMMIT;").unwrap();
        drop(s);
        if clean {
            assert!(instance.checkpoint_report().1.is_empty());
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn custom_identity_survives_deletion_rollback_rebuild_and_restart() {
    let dir = std::env::temp_dir().join(format!("pql_custom_identity_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE Rising(id INT IDENTITY(10,3), v INT);
            CREATE TABLE Falling(id INT IDENTITY(10,-3) PRIMARY KEY, v INT);
            INSERT Rising(v) VALUES(1),(2);
            INSERT Falling(v) VALUES(1),(2);
            BEGIN TRAN;
            INSERT Rising(v) SELECT v FROM Falling;
            INSERT Falling(v) VALUES(3),(4);
            ROLLBACK;
            DELETE FROM Rising;
            DELETE FROM Falling;
            ALTER TABLE Falling ADD CONSTRAINT ok_v CHECK(v>0);").unwrap();
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        for (sql, expected) in [
            ("INSERT Rising(v) VALUES(5); SELECT id FROM Rising", 22),
            ("INSERT Falling(v) VALUES(5); SELECT id FROM Falling", -2),
            ("SELECT CAST(IDENT_CURRENT('Falling') AS INT)", -2),
            ("SELECT CAST(last_value AS INT) FROM sys.identity_columns WHERE object_id=OBJECT_ID('Rising')", 22),
            ("DBCC CHECKIDENT ('Rising', RESEED, 40); INSERT Rising(v) VALUES(6); SELECT id FROM Rising WHERE v=6", 43),
            ("TRUNCATE TABLE Falling; INSERT Falling(v) VALUES(6); SELECT id FROM Falling", 10),
            ("DROP TABLE Rising; CREATE TABLE Rising(id INT IDENTITY(5,2), v INT);
              INSERT Rising(v) VALUES(1); SELECT id FROM Rising", 5),
        ] {
            let out = s.execute_batch(sql).unwrap();
            let rows = out.iter().find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(&rs.rows),
                _ => None,
            }).unwrap();
            assert_eq!(rows, &vec![vec![SqlValue::Int(expected)]], "{sql}");
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn concurrent_custom_identity_allocations_are_distinct_without_a_unique_index() {
    let db = Instance::in_memory().unwrap();
    let mut reader = Engine::new(db.clone()).open_session("master", "sa").unwrap();
    reader.execute_batch("CREATE TABLE Tickets(id INT IDENTITY(100,-2), v INT)").unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let db = db.clone();
            let start = &start;
            scope.spawn(move || {
                let mut writer = Engine::new(db).open_session("master", "sa").unwrap();
                start.wait();
                for _ in 0..20 {
                    writer.execute_batch("INSERT Tickets(v) VALUES(1),(2)").unwrap();
                }
            });
        }
    });
    let output = reader.execute_batch("SELECT id FROM Tickets ORDER BY id DESC").unwrap();
    let expected: Vec<_> = (0..80).map(|i| vec![SqlValue::Int(100 - 2*i)]).collect();
    assert!(output.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows == expected)), "{output:?}");
}

#[test]
fn identity_follows_insert_top_cardinality_and_preserves_defaults() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE TopKeys(id TINYINT IDENTITY(253,1), v INT DEFAULT 42);
        CREATE TABLE OnlyId(id INT IDENTITY(10,3) PRIMARY KEY);").unwrap();
    let out = s.execute_batch("INSERT OnlyId DEFAULT VALUES;
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT TOP (0) TopKeys(v) VALUES(1),(2);
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT TopKeys DEFAULT VALUES;
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT TOP (1) TopKeys(v) VALUES(3),(4),(5);
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        DECLARE @n INT=1; INSERT TOP (@n) TopKeys(v) VALUES(6),(7);
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT TOP (0) TopKeys(v) VALUES(8);
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT TOP (0) TopKeys(v) SELECT 9;
        SELECT CAST(SCOPE_IDENTITY() AS INT);").unwrap();
    let values: Vec<_> = out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(rs) => Some(rs.rows[0][0].clone()),
        _ => None,
    }).collect();
    assert_eq!(values, [10,10,253,254,255,255,255].map(SqlValue::Int));
    let out = s.execute_batch("SELECT CAST(SCOPE_IDENTITY() AS INT), CAST(@@IDENTITY AS INT)").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r)
        if r.rows == vec![vec![SqlValue::Int(255), SqlValue::Int(255)]])), "{out:?}");
    let out = s.execute_batch("SELECT v FROM TopKeys WHERE id=253").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r)
        if r.rows == vec![vec![SqlValue::Int(42)]])), "{out:?}");
    assert_eq!(s.execute_batch("INSERT TopKeys DEFAULT VALUES").unwrap_err().number, 8115);
}

#[test]
fn invalid_top_never_turns_into_an_unbounded_write() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE LimitTarget(v INT); INSERT LimitTarget VALUES(1),(2),(3)").unwrap();
    for (expected, sql) in [
        (127, "UPDATE TOP (-1) LimitTarget SET v=0"),
        (127, "DECLARE @n INT=-1; DELETE TOP (@n) FROM LimitTarget"),
        (1031, "DELETE TOP (101) PERCENT FROM LimitTarget"),
        (1031, "UPDATE TOP (-0.1) PERCENT LimitTarget SET v=0"),
        (1031, "INSERT TOP (101) PERCENT LimitTarget(v) VALUES(4)"),
        (1031, "SELECT TOP (-1) PERCENT v FROM LimitTarget"),
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, expected, "{sql}");
    }
    let out = s.execute_batch("SELECT v FROM LimitTarget ORDER BY v").unwrap();
    let expected: Vec<_> = (1..=3).map(|i| vec![SqlValue::Int(i)]).collect();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows==expected)), "{out:?}");
    let out = s.execute_batch("DELETE TOP (0.000001) PERCENT FROM LimitTarget; SELECT COUNT(*) FROM LimitTarget").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows==vec![vec![SqlValue::Int(2)]])), "{out:?}");
}

#[test]
fn rowcount_limits_statement_results_without_truncating_nested_relations() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("CREATE TABLE SourceRows(v INT);
        INSERT SourceRows VALUES(1),(2),(3),(4),(5),(6);
        CREATE TABLE Limited(id INT IDENTITY(10,2), v INT);
        SET ROWCOUNT 2;
        SELECT COUNT(*) FROM (SELECT v FROM SourceRows) AS q;
        WITH Items AS (SELECT v FROM SourceRows) SELECT SUM(v) FROM Items;
        INSERT TOP (50) PERCENT Limited(v) SELECT v FROM SourceRows;
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT Limited(v) VALUES(7),(8),(9);
        SELECT CAST(SCOPE_IDENTITY() AS INT);
        INSERT TOP (1) Limited(v) VALUES(10),(11),(12);
        SET ROWCOUNT 0;
        SELECT COUNT(*) FROM Limited;").unwrap();
    let values: Vec<_> = out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(rs) => Some(rs.rows[0][0].clone()),
        _ => None,
    }).collect();
    assert_eq!(values, [6,21,14,18,6].map(SqlValue::Int));
}

#[test]
fn limited_default_values_preserve_declared_defaults_and_rowid_names() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("CREATE TABLE DefaultsOnly(id INT IDENTITY PRIMARY KEY,
            rowid INT DEFAULT 17, v INT DEFAULT 42);
        INSERT TOP (0) DefaultsOnly DEFAULT VALUES;
        INSERT TOP (50) PERCENT DefaultsOnly DEFAULT VALUES;
        SELECT id,rowid,v FROM DefaultsOnly").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if
        rs.rows == vec![vec![SqlValue::Int(1),SqlValue::Int(17),SqlValue::Int(42)]])), "{out:?}");
}

#[test]
fn invalid_pagination_does_not_write_the_entire_source() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Pages(v INT); INSERT Pages VALUES(1),(2),(3); CREATE TABLE SinkPage(v INT)").unwrap();
    for (offset, fetch, number) in [(-1, 1, 10742), (0, 0, 10744), (0, -1, 10744)] {
        let sql = format!("DECLARE @off INT={offset}, @n INT={fetch};
            INSERT SinkPage SELECT v FROM Pages ORDER BY v OFFSET @off ROWS FETCH NEXT @n ROWS ONLY");
        assert_eq!(s.execute_batch(&sql).expect_err(&sql).number, number);
    }
    for (sql, number) in [
        ("SELECT TOP (1) v FROM Pages ORDER BY v OFFSET 0 ROWS",10741),
        ("SELECT v FROM Pages ORDER BY v OFFSET 0.5 ROWS",10743),
        ("SELECT v FROM Pages ORDER BY v OFFSET 0 ROWS FETCH NEXT 0 ROWS ONLY",10744),
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, number, "{sql}");
    }
    let out = s.execute_batch("INSERT SinkPage SELECT v FROM Pages ORDER BY v OFFSET 1 ROW FETCH FIRST 1 ROW ONLY;
        SELECT v FROM SinkPage").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows == vec![vec![SqlValue::Int(2)]])), "{out:?}");
}

#[test]
fn write_limits_use_unique_physical_keys_when_rowid_is_a_user_column() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Shadowed(id INT PRIMARY KEY, RowID INT, _rowid_ INT, v INT);
        INSERT Shadowed VALUES (1,7,8,10),(2,7,8,20),(3,7,8,30),(4,7,8,40);
        CREATE TABLE Repeated(k INT); INSERT Repeated VALUES(1),(1),(1),(2),(3),(4);").unwrap();
    for (sql, expected) in [
        ("UPDATE TOP (1) Shadowed SET v=0; SELECT COUNT(*) FROM Shadowed WHERE v=0",1),
        ("UPDATE TOP (50) PERCENT s SET v=-1 FROM Shadowed s JOIN Repeated r ON r.k=s.id;
          SELECT COUNT(*) FROM Shadowed WHERE v=-1",2),
        ("DELETE TOP (2) s FROM Shadowed s JOIN Repeated r ON r.k=s.id; SELECT COUNT(*) FROM Shadowed",2),
        ("DELETE TOP (1) Shadowed; SELECT COUNT(*) FROM Shadowed",1),
    ] {
        let out = s.execute_batch(sql).unwrap();
        assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs)
            if rs.rows==vec![vec![SqlValue::Int(expected)]])), "{sql}: {out:?}");
    }
    s.execute_batch("CREATE TABLE Hidden(rowid INT,_rowid_ INT,oid INT); INSERT Hidden VALUES(1,1,1)").unwrap();
    assert!(s.execute_batch("DELETE TOP (1) Hidden").is_err());
    let out = s.execute_batch("SELECT COUNT(*) FROM Hidden").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows==vec![vec![SqlValue::Int(1)]])));
}

#[test]
fn derived_write_limits_and_rowversion_ignore_user_rowid_values() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE ShadowRv(rowid INT, v INT, stamp ROWVERSION);
        INSERT ShadowRv(rowid,v) VALUES(7,1),(7,2),(7,3);
GO
        CREATE VIEW Editable AS SELECT rowid,v FROM ShadowRv;").unwrap();
    for (sql, expected) in [
        ("SELECT COUNT(DISTINCT stamp) FROM ShadowRv", 3),
        ("WITH eligible AS (SELECT rowid,v FROM ShadowRv) UPDATE TOP (1) eligible SET v=9;
          SELECT COUNT(*) FROM ShadowRv WHERE v=9",1),
        ("DELETE TOP (1) FROM Editable; SELECT COUNT(*) FROM ShadowRv",2),
    ] {
        let out = s.execute_batch(sql).unwrap();
        assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs)
            if rs.rows==vec![vec![SqlValue::Int(expected)]])), "{sql}: {out:?}");
    }
}

#[test]
fn merge_and_fulltext_use_the_physical_key_for_shadowed_tables() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Docs(id INT CONSTRAINT pk_docs PRIMARY KEY, rowid INT, body NVARCHAR(40));
        INSERT Docs VALUES(1,8,N'apple'),(2,8,N'pear'),(3,8,N'plum');
        CREATE FULLTEXT CATALOG FtDocs;
        CREATE FULLTEXT INDEX ON Docs(body) KEY INDEX pk_docs ON FtDocs;
        MERGE Docs AS t USING (VALUES(1,N'orange')) AS s(id,body) ON t.id=s.id
        WHEN MATCHED THEN UPDATE SET body=s.body;
        MERGE Docs AS t USING (VALUES(2)) AS s(id) ON t.id=s.id WHEN MATCHED THEN DELETE;").unwrap();
    let out = s.execute_batch("SELECT id FROM Docs WHERE CONTAINS(body,N'orange');
        SELECT id FROM Docs WHERE CONTAINS(body,N'plum')").unwrap();
    let ids: Vec<_> = out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(rs) => Some(rs.rows.clone()),
        _ => None,
    }).collect();
    assert_eq!(ids, [vec![vec![SqlValue::Int(1)]],vec![vec![SqlValue::Int(3)]]]);
}

#[test]
fn merge_matches_against_the_original_target_and_rejects_repeated_actions() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Reconcile(k INT,v INT); INSERT Reconcile VALUES(1,10)").unwrap();
    // The server deletes a row once, also when several rows match it.
    for action in ["UPDATE SET v=s.v", "UPDATE SET v=1", "DELETE WHEN MATCHED THEN UPDATE SET v=1"] {
        let sql = format!("MERGE Reconcile AS t USING (VALUES(1,20),(1,30)) AS s(k,v)
            ON t.k=s.k WHEN MATCHED {}THEN {action};", if action.starts_with("DELETE") { "AND s.v=20 " } else { "" });
        assert_eq!(s.execute_batch(&sql).expect_err(&sql).number, 8672);
    }
    let out = s.execute_batch("MERGE Reconcile AS t USING (VALUES(1,20),(2,30),(2,40)) AS s(k,v)
        ON t.k=s.k WHEN MATCHED THEN UPDATE SET k=2,v=t.v+s.v
        WHEN NOT MATCHED THEN INSERT(k,v) VALUES(s.k,s.v)
        WHEN NOT MATCHED BY SOURCE THEN DELETE;
        SELECT k,v FROM Reconcile ORDER BY v;").unwrap();
    let expected: Vec<_> = [30,30,40].into_iter().map(|v| vec![SqlValue::Int(2),SqlValue::Int(v)]).collect();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs) if rs.rows==expected)), "{out:?}");
}

#[test]
fn merge_assignments_share_identity_capacity_and_transaction_boundaries() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE MergeLimits(id INT IDENTITY(10,3), k INT, v NVARCHAR(2));
        INSERT MergeLimits(k,v) VALUES(1,N'ok')").unwrap();
    for (sql, number) in [
        ("MERGE MergeLimits t USING (VALUES(1)) s(k) ON t.k=s.k WHEN MATCHED THEN UPDATE SET id=1;",8102),
        ("MERGE MergeLimits t USING (VALUES(2)) s(k) ON t.k=s.k WHEN NOT MATCHED THEN INSERT(id,k) VALUES(2,s.k);",544),
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, number);
    }
    for sql in [
        "MERGE MergeLimits t USING (VALUES(1)) s(k) ON t.k=s.k WHEN MATCHED THEN UPDATE SET v=N'abc';",
        "MERGE MergeLimits t USING (VALUES(1,N'a'),(2,N'abc')) s(k,v) ON t.k=s.k
          WHEN MATCHED THEN UPDATE SET v=s.v WHEN NOT MATCHED THEN INSERT(k,v) VALUES(s.k,s.v);",
    ] {
        assert!(matches!(s.execute_batch(sql).expect_err(sql).number, 8152 | 2628));
    }
    let out = s.execute_batch("BEGIN TRAN;
        MERGE MergeLimits t USING (VALUES(2),(3)) s(k) ON t.k=s.k WHEN NOT MATCHED THEN INSERT(k) VALUES(s.k);
        SELECT CAST(SCOPE_IDENTITY() AS INT); ROLLBACK;
        SELECT id,k,v FROM MergeLimits").unwrap();
    let results: Vec<_> = out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(rs) => Some(rs.rows.clone()),
        _ => None,
    }).collect();
    assert_eq!(results, [vec![vec![SqlValue::Int(16)]],
        vec![vec![SqlValue::Int(10),SqlValue::Int(1),SqlValue::String("ok".into())]]]);
}

#[test]
fn merge_checks_source_and_only_the_declared_target_actions() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE MergeInput(k INT);
        CREATE TABLE MergeOutput(k INT, v INT);
        INSERT MergeInput VALUES(1); INSERT MergeOutput VALUES(1,10);
        CREATE USER merge_writer WITHOUT LOGIN;
        GRANT SELECT ON MergeOutput TO merge_writer;
        GRANT UPDATE ON MergeOutput TO merge_writer;
        EXECUTE AS USER='merge_writer'").unwrap();
    let update = "MERGE MergeOutput AS t USING MergeInput AS s ON t.k=s.k WHEN MATCHED THEN UPDATE SET v=20;";
    assert_eq!(s.execute_batch(update).unwrap_err().number, 229);
    s.execute_batch("REVERT; GRANT SELECT ON MergeInput TO merge_writer; EXECUTE AS USER='merge_writer'").unwrap();
    s.execute_batch(update).unwrap();
    s.execute_batch("REVERT; GRANT INSERT ON MergeOutput TO merge_writer; EXECUTE AS USER='merge_writer'").unwrap();
    for sql in [
        "MERGE MergeOutput AS t USING MergeInput AS s ON t.k=s.k WHEN MATCHED THEN DELETE;",
        "MERGE MergeOutput AS t USING MergeInput AS s ON t.k=s.k WHEN NOT MATCHED BY SOURCE THEN DELETE;",
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, 229);
    }
    let out = s.execute_batch("REVERT; SELECT v FROM MergeOutput").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==vec![vec![SqlValue::Int(20)]])));
}

#[test]
fn merge_filters_both_matched_and_source_missing_target_rows() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE PolicyTarget(k INT, tenant INT, v INT);
        INSERT PolicyTarget VALUES(1,1,10),(2,1,20),(1,2,30),(2,2,40);
        GO
        CREATE FUNCTION dbo.visible_tenant(@t INT) RETURNS TABLE WITH SCHEMABINDING
        AS RETURN SELECT 1 AS allowed WHERE @t=1;
        GO
        CREATE SECURITY POLICY dbo.OnlyFirst ADD FILTER PREDICATE dbo.visible_tenant(tenant)
          ON dbo.PolicyTarget WITH (STATE=ON);").unwrap();
    s.execute_batch("MERGE PolicyTarget AS t USING (VALUES(1)) AS s(k) ON t.k=s.k
        WHEN MATCHED THEN UPDATE SET v=99
        WHEN NOT MATCHED BY SOURCE THEN DELETE;").unwrap();
    let out = s.execute_batch("DROP SECURITY POLICY dbo.OnlyFirst; SELECT v FROM PolicyTarget ORDER BY v").unwrap();
    let expected: Vec<_> = [30,40,99].into_iter().map(|v| vec![SqlValue::Int(v)]).collect();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==expected)), "{out:?}");
}

#[test]
fn merge_after_triggers_receive_action_rows_and_statement_count() {
    use SqlValue::{Int as I, Null as N};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Inventory(k INT PRIMARY KEY,v INT);
        INSERT Inventory VALUES(1,10),(2,20);
        CREATE TABLE Audit(op INT,total INT,old_n INT,new_n INT,old_sum INT,new_sum INT);").unwrap();
    for (op, event) in [(1,"INSERT"),(2,"UPDATE"),(3,"DELETE")] {
        s.execute_batch(&format!("CREATE TRIGGER audit{op} ON Inventory AFTER {event} AS BEGIN
            DECLARE @total INT=@@ROWCOUNT;
            INSERT Audit SELECT {op},@total,(SELECT COUNT(*) FROM deleted),(SELECT COUNT(*) FROM inserted),
                (SELECT SUM(v) FROM deleted),(SELECT SUM(v) FROM inserted);
            END")).unwrap();
    }
    let out = s.execute_batch("MERGE Inventory AS t USING (VALUES(1,11),(3,33),(4,44)) AS s(k,v) ON t.k=s.k
        WHEN MATCHED THEN UPDATE SET v=s.v
        WHEN NOT MATCHED THEN INSERT(k,v) VALUES(s.k,s.v)
        WHEN NOT MATCHED BY SOURCE THEN DELETE;
        SELECT @@ROWCOUNT; SELECT * FROM Audit ORDER BY op").unwrap();
    let expected = vec![vec![I(1),I(4),I(0),I(2),N,I(77)],vec![I(2),I(4),I(1),I(1),I(10),I(11)],
                        vec![I(3),I(4),I(1),I(0),I(20),N]];
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==expected)), "{out:?}");
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![I(4)]])), "{out:?}");
    let out = s.execute_batch("DELETE FROM Audit;
        MERGE Inventory AS t USING (VALUES(99)) AS s(k) ON t.k=s.k WHEN MATCHED THEN UPDATE SET v=0;
        SELECT * FROM Audit").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![I(2),I(0),I(0),I(0),N,N]])), "{out:?}");
}

#[test]
fn merge_trigger_failure_reverts_base_rows_and_audit_writes() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Items(k INT PRIMARY KEY,v INT);
        INSERT Items VALUES(1,10); CREATE TABLE Audit(v INT);").unwrap();
    s.execute_batch("CREATE TRIGGER fail_write ON Items AFTER UPDATE AS BEGIN
        INSERT Audit SELECT v FROM inserted;
        THROW 51000, 'audit failure', 1;
        END").unwrap();
    let sql = "MERGE Items AS t USING (VALUES(1,11),(2,22)) AS s(k,v) ON t.k=s.k
        WHEN MATCHED THEN UPDATE SET v=s.v WHEN NOT MATCHED THEN INSERT(k,v) VALUES(s.k,s.v)";
    assert_eq!(s.execute_batch(&format!("{sql} OUTPUT inserted.k;")).unwrap_err().number, 334);
    assert_eq!(s.execute_batch(&format!("{sql};")).unwrap_err().number, 51000);
    let out = s.execute_batch("SELECT v FROM Items UNION ALL SELECT v FROM Audit").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![SqlValue::Int(10)]])), "{out:?}");
}

#[test]
fn merge_assignment_subqueries_read_the_pre_write_target() {
    use SqlValue::Int as I;
    for source in ["(1),(2),(3)", "(3),(2),(1)"] {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        let out = s.execute_batch(&format!("CREATE TABLE Stock(k INT PRIMARY KEY, qty INT);
            INSERT Stock VALUES(1,10),(2,20);
            MERGE Stock AS t USING (VALUES {source}) AS s(k) ON t.k=s.k
            WHEN MATCHED THEN UPDATE SET qty=(SELECT SUM(x.qty) FROM Stock AS x)+s.k
            WHEN NOT MATCHED THEN INSERT(k,qty) VALUES(s.k,(SELECT SUM(x.qty) FROM Stock AS x)+s.k);
            SELECT k,qty FROM Stock ORDER BY k;")).unwrap();
        let expected = vec![vec![I(1),I(31)],vec![I(2),I(32)],vec![I(3),I(33)]];
        assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==expected)), "{source}: {out:?}");
    }
}

#[test]
fn duplicate_write_targets_fail_before_any_rows_are_changed() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE W(k INT,v INT,a INT,b INT,c INT,d INT,e INT,f INT); INSERT W(k,v) VALUES(1,10); CREATE TABLE LogW(v INT);").unwrap();
    for sql in [
        "UPDATE W SET v=20,V=30 WHERE k=99",
        "UPDATE W SET v=20,V=30",
        "INSERT W(k,v,V) VALUES(2,20,30)",
        "INSERT W(k,v,V) SELECT 2,20,30",
        "INSERT W(k,v,a,b,c,d,e,f,V) VALUES(2,20,1,2,3,4,5,6,30)",
        "MERGE W AS t USING (VALUES(99)) AS s(k) ON t.k=s.k WHEN MATCHED THEN UPDATE SET v=20,V=30;",
        "MERGE W AS t USING (VALUES(1)) AS s(k) ON t.k=s.k WHEN NOT MATCHED THEN INSERT(k,v,V) VALUES(2,20,30);",
        "MERGE W AS t USING (VALUES(1)) AS s(k) ON t.k=s.k WHEN NOT MATCHED BY SOURCE THEN UPDATE SET v=20,V=30;",
        "UPDATE W SET v=20 OUTPUT inserted.k,inserted.v INTO LogW(v,V)",
    ] {
        let err = s.execute_batch(sql).expect_err(sql);
        assert_eq!(err.number,264,"{sql}: {err:?}");
    }
    s.execute_batch("CREATE TRIGGER intercept ON W INSTEAD OF INSERT, UPDATE AS BEGIN INSERT LogW VALUES(99); END").unwrap();
    for sql in ["INSERT W(k,v,V) VALUES(2,20,30)", "UPDATE W SET v=20,V=30"] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, 264);
    }
    let out = s.execute_batch("SELECT v FROM W UNION ALL SELECT v FROM LogW").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![SqlValue::Int(10)]])), "{out:?}");
}

#[test]
fn transition_expressions_share_typed_output_and_rollback() {
    use SqlValue::{Int as I, String as S};
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Stock(k INT PRIMARY KEY,qty INT); INSERT Stock VALUES(1,10);
        CREATE TABLE Deltas(delta TINYINT)").unwrap();
    let out = s.execute_batch("UPDATE Stock SET qty=13 OUTPUT inserted.qty-deleted.qty AS Delta,
        CASE WHEN inserted.qty>deleted.qty THEN 'up' ELSE 'down' END AS Direction;").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![I(3),S("up".into())]]
        && r.columns[0].sql_type==pockettsql_types::SqlType::Int)), "{out:?}");
    let sql = "MERGE Stock AS t USING (VALUES(1,16,5)) AS s(k,n,w) ON s.k=t.k WHEN MATCHED THEN UPDATE SET qty=s.n";
    let out = s.execute_batch(&format!("{sql} OUTPUT s.*, (inserted.qty-deleted.qty)*s.w AS Weighted,
        CASE WHEN $action='UPDATE' THEN UPPER($action) ELSE 'other' END AS Kind;")).unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![I(1),I(16),I(5),I(15),S("UPDATE".into())]]
        && r.columns.len()==5 && r.columns[2].name=="w" && r.columns[3].sql_type==pockettsql_types::SqlType::Int)), "{out:?}");
    let sql = sql.replace("1,16,5","1,300,5");
    let direct = s.execute_batch("INSERT Deltas VALUES(300)").unwrap_err();
    assert_eq!(direct.number, 220);
    let via_output = s.execute_batch(&format!("{sql} OUTPUT inserted.qty INTO Deltas;")).unwrap_err();
    assert_eq!(via_output.number, direct.number);
    assert_eq!(s.execute_batch("UPDATE Stock SET qty=17 OUTPUT inserted.qty+2147483647").unwrap_err().number,8115);
    let out = s.execute_batch("SELECT qty FROM Stock UNION ALL SELECT delta FROM Deltas").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![I(16)]])), "{out:?}");
}

#[test]
fn output_rejects_non_scalar_work_before_mutation() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Totals(v INT); INSERT Totals VALUES(2)").unwrap();
    for (sql, number) in [
        ("UPDATE Totals SET v=3 OUTPUT COALESCE(SUM(inserted.v),0)",158),
        ("DELETE Totals OUTPUT MAX(deleted.v)",158),
        ("INSERT Totals OUTPUT COUNT(*) VALUES(4)",158),
        ("UPDATE Totals SET v=4 OUTPUT ROW_NUMBER() OVER(ORDER BY inserted.v)",4108),
        ("MERGE Totals AS t USING (VALUES(1)) AS s(k) ON t.v=s.k WHEN MATCHED THEN DELETE OUTPUT AVG(deleted.v);",158),
        ("UPDATE Totals SET v=5 OUTPUT (SELECT MAX(v) FROM Totals)",10705),
    ] {
        let err = s.execute_batch(sql).expect_err(sql);
        assert_eq!(err.number,number,"{sql}: {err:?}");
    }
    let out = s.execute_batch("SELECT v FROM Totals").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![SqlValue::Int(2)]])), "{out:?}");
}

#[test]
fn insert_exec_checks_every_result_shape_and_assignment() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE ImportRows(id INT IDENTITY(10,3), n TINYINT, label NVARCHAR(3));
        CREATE TABLE Calls(v INT)").unwrap();
    for (name, query, error) in [
        ("WideRows", "SELECT 2,N'ok',4",213),
        ("ShortRows", "SELECT 2",213),
        ("EmptyWide", "SELECT 2,N'ok',4 WHERE 1=0",213),
        ("OverRows", "SELECT 300,N'ok'",8114),
        ("LongRows", "SELECT 2,N'long'",8152),
    ] {
        s.execute_batch(&format!("CREATE PROCEDURE {name} AS BEGIN INSERT Calls VALUES(1);
            SELECT 1,N'ok'; {query}; END")).unwrap();
        let sql = format!("INSERT ImportRows(n,label) EXEC {name}");
        let err = s.execute_batch(&sql).expect_err(&sql);
        assert_eq!(err.number,error,"{name}: {err:?}");
        let out = s.execute_batch("SELECT id FROM ImportRows UNION ALL SELECT v FROM Calls").unwrap();
        assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows.is_empty())), "{out:?}");
    }
    s.execute_batch("CREATE PROCEDURE ValidRows AS BEGIN SELECT 1,N'one'; SELECT '2',N'two'; END").unwrap();
    let out = s.execute_batch("INSERT ImportRows(n,label) EXEC ValidRows; SELECT n,label FROM ImportRows ORDER BY id").unwrap();
    let expected = vec![vec![SqlValue::TinyInt(1),SqlValue::String("one".into())],
                        vec![SqlValue::TinyInt(2),SqlValue::String("two".into())]];
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==expected)), "{out:?}");
}

#[test]
fn instead_of_insert_binds_transition_rows_before_trigger_execution() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Feed(n TINYINT, label NVARCHAR(3)); CREATE TABLE Seen(n INT,label NVARCHAR(30))").unwrap();
    s.execute_batch("CREATE TRIGGER capture_feed ON Feed INSTEAD OF INSERT AS BEGIN INSERT Seen SELECT n,label FROM inserted; END").unwrap();
    s.execute_batch("CREATE PROCEDURE feedwide AS BEGIN SELECT 1,N'ok',3; END").unwrap();
    s.execute_batch("CREATE PROCEDURE feedover AS BEGIN SELECT 300,N'ok'; END").unwrap();
    for (sql, number) in [
        ("INSERT Feed VALUES(1,N'ok',3)",213),
        ("INSERT Feed(n,label) SELECT 2",120),
        ("INSERT Feed(n,bad) SELECT 1,2 WHERE 1=0",207),
        ("INSERT Feed VALUES(300,N'ok')",220),
        ("INSERT Feed SELECT 1,N'long'",2628),
        ("INSERT Feed EXEC feedwide",213),
        ("INSERT Feed EXEC feedover",220),
    ] {
        let err = s.execute_batch(sql).expect_err(sql);
        assert_eq!(err.number, number, "{sql}: {err:?}");
    }
    let out = s.execute_batch("INSERT Feed(label,n) VALUES(N'ok',2); SELECT n,label FROM Seen").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![SqlValue::Int(2),SqlValue::String("ok".into())]])), "{out:?}");
}

#[test]
fn output_destinations_require_insert_permission_for_every_action() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Src(k INT); CREATE TABLE Sink(k INT);
        INSERT Src VALUES(1); CREATE USER output_writer WITHOUT LOGIN;
        GRANT SELECT ON Src TO output_writer; GRANT INSERT ON Src TO output_writer;
        GRANT DELETE ON Src TO output_writer; GRANT UPDATE ON Src TO output_writer;
        EXECUTE AS USER='output_writer'").unwrap();
    for sql in [
        "INSERT Src OUTPUT inserted.k INTO Sink VALUES(2)",
        "UPDATE Src SET k=3 OUTPUT deleted.k INTO Sink",
        "DELETE Src OUTPUT deleted.k INTO Sink",
        "DELETE Src OUTPUT deleted.k INTO Sink WHERE k=999",
        "MERGE Src AS t USING (VALUES(1)) AS s(k) ON t.k=s.k WHEN MATCHED THEN DELETE OUTPUT deleted.k INTO Sink;",
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number,229,"{sql}");
    }
    let out = s.execute_batch("REVERT; GRANT INSERT ON Sink TO output_writer; EXECUTE AS USER='output_writer';
        UPDATE Src SET k=4 OUTPUT deleted.k INTO Sink; REVERT;
        SELECT k FROM Sink UNION ALL SELECT k FROM Src ORDER BY k").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![SqlValue::Int(1)],vec![SqlValue::Int(4)]])), "{out:?}");
}

#[test]
fn output_rejects_ineligible_destinations_even_without_matches() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Src(k INT); CREATE TABLE ParentK(k INT PRIMARY KEY);
        CREATE TABLE ChildK(k INT, CONSTRAINT FKOutput FOREIGN KEY(k) REFERENCES ParentK(k));
        CREATE TABLE CheckedK(k INT, CONSTRAINT CKOutput CHECK(k>0));
        CREATE TABLE TriggerK(k INT);").unwrap();
    s.execute_batch("CREATE VIEW SinkView AS SELECT k FROM TriggerK").unwrap();
    s.execute_batch("CREATE TRIGGER SinkLog ON TriggerK AFTER UPDATE AS BEGIN SELECT 1; END").unwrap();
    for (dest, number) in [("SinkView",330),("TriggerK",331),("ParentK",332),("ChildK",332),("CheckedK",333)] {
        let sql = format!("DELETE Src OUTPUT deleted.k INTO {dest} WHERE k=999");
        let err = s.execute_batch(&sql).expect_err(&sql);
        assert_eq!(err.number,number,"{dest}: {err:?}");
    }
    // The server compiles the whole batch while the trigger is enabled.
    let batch = "DISABLE TRIGGER SinkLog ON TriggerK; INSERT Src OUTPUT inserted.k INTO TriggerK VALUES(4)";
    assert_eq!(s.execute_batch(batch).unwrap_err().number, 331);
    s.execute_batch("DISABLE TRIGGER SinkLog ON TriggerK").unwrap();
    s.execute_batch("INSERT Src OUTPUT inserted.k INTO TriggerK VALUES(4)").unwrap();
}

#[test]
fn trigger_and_output_share_transition_rows_for_every_write() {
    use SqlValue::Int as I;
    for timing in ["AFTER","INSTEAD OF"] {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE Src(k INT); INSERT Src VALUES(1),(2);
            CREATE TABLE Captured(k INT); CREATE TABLE Seen(k INT)").unwrap();
        s.execute_batch(&format!("CREATE TRIGGER capture_write ON Src {timing} INSERT,UPDATE,DELETE AS BEGIN
            INSERT Seen SELECT k FROM inserted; INSERT Seen SELECT -k FROM deleted; END")).unwrap();
        for sql in [
            "INSERT Src OUTPUT inserted.k VALUES(8)",
            "UPDATE Src SET k=20 OUTPUT deleted.k",
            "DELETE Src OUTPUT deleted.k",
        ] {
            assert_eq!(s.execute_batch(sql).expect_err(sql).number,334,"{timing}: {sql}");
        }
        let out = s.execute_batch("INSERT Src OUTPUT inserted.k INTO Captured VALUES(3),(4);
            UPDATE Src SET k=k+10 OUTPUT inserted.k-deleted.k INTO Captured WHERE k=1;
            DELETE Src OUTPUT -deleted.k INTO Captured WHERE k=2;
            SELECT k FROM Captured ORDER BY k; SELECT k FROM Seen ORDER BY k").unwrap();
        for values in [vec![-2,3,4,10],vec![-2,-1,3,4,11]] {
            let expected: Vec<_> = values.into_iter().map(|v| vec![I(v)]).collect();
            assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==expected)), "{timing}: {out:?}");
        }
    }
}

#[test]
fn output_reads_require_select_on_referenced_images_only() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE ProtectedRows(k INT); CREATE TABLE CaptureRows(v INT);
        INSERT ProtectedRows VALUES(10); CREATE USER write_only WITHOUT LOGIN;
        GRANT INSERT ON ProtectedRows TO write_only; GRANT DELETE ON ProtectedRows TO write_only;
        GRANT UPDATE ON ProtectedRows TO write_only; GRANT INSERT ON CaptureRows TO write_only;
        EXECUTE AS USER='write_only'").unwrap();
    for sql in [
        "INSERT ProtectedRows OUTPUT inserted.* VALUES(1)",
        "INSERT ProtectedRows OUTPUT inserted.k+10 INTO CaptureRows VALUES(1)",
        "UPDATE ProtectedRows SET k=2 OUTPUT ISNULL(deleted.k,0)",
        "DELETE ProtectedRows OUTPUT deleted.k INTO CaptureRows",
        "MERGE ProtectedRows AS t USING (VALUES(1)) AS s(k) ON t.k=s.k WHEN MATCHED THEN DELETE OUTPUT deleted.k;",
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number,229,"{sql}");
    }
    let out = s.execute_batch("INSERT ProtectedRows OUTPUT 7 INTO CaptureRows VALUES(20);
        REVERT; SELECT k FROM ProtectedRows UNION ALL SELECT v FROM CaptureRows ORDER BY k").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![SqlValue::Int(7)],vec![SqlValue::Int(10)],vec![SqlValue::Int(20)]])), "{out:?}");
}

#[test]
fn captured_rows_share_the_destination_identity_counter() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE SourceK(k INT);
        CREATE TABLE SinkK(seq INT IDENTITY(10,3), k INT, label NVARCHAR(4));
        INSERT SourceK OUTPUT inserted.k,N'ins' INTO SinkK VALUES(1),(2);
        UPDATE SourceK SET k=5 OUTPUT deleted.k,N'upd' INTO SinkK(k,label) WHERE k=1;
        DELETE SourceK OUTPUT deleted.k,N'del' INTO SinkK(k,label) WHERE k=2;
        MERGE SourceK AS t USING (VALUES(5)) AS s(k) ON t.k=s.k
            WHEN MATCHED THEN UPDATE SET k=6 OUTPUT inserted.k,N'mrg' INTO SinkK(k,label);
        INSERT SinkK(k,label) VALUES(7,N'dir');").unwrap();
    let out = s.execute_batch("SELECT seq FROM SinkK ORDER BY seq").unwrap();
    let expected: Vec<_> = [10,13,16,19,22,25].into_iter().map(|v| vec![I(v)]).collect();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==expected)), "{out:?}");
    s.execute_batch("CREATE TABLE Bounded(seq TINYINT IDENTITY(255,1),k INT)").unwrap();
    assert_eq!(s.execute_batch("INSERT SourceK OUTPUT inserted.k INTO Bounded VALUES(8),(9)").unwrap_err().number,8115);
    let out = s.execute_batch("SELECT k FROM SourceK UNION ALL SELECT k FROM Bounded").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![I(6)]])), "{out:?}");
}

#[test]
fn output_identity_is_published_without_losing_explicit_source_values() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("CREATE TABLE Z(id INT IDENTITY(50,5),v INT);
        CREATE TABLE Y(id INT IDENTITY(10,3),v INT);
        INSERT Y(v) VALUES(7),(9);
        SET IDENTITY_INSERT Z ON;
        INSERT Z(id,v) OUTPUT inserted.id INTO Y(v) VALUES(88,8);
        SELECT CAST(SCOPE_IDENTITY() AS INT),CAST(@@IDENTITY AS INT);
        SET IDENTITY_INSERT Z OFF;").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![I(16),I(16)]])), "{out:?}");
    let err = s.execute_batch("INSERT Z(v) OUTPUT inserted.v,inserted.id INTO Y(id,v) VALUES(1000)").unwrap_err();
    assert_eq!(err.number,544);
    let out = s.execute_batch("SELECT id,v FROM Y WHERE v=88; SELECT id,v FROM Z").unwrap();
    for row in [vec![I(16),I(88)],vec![I(88),I(8)]] {
        assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[row.clone()])), "{out:?}");
    }
}

#[test]
fn hidden_returning_obeys_outer_transactions_and_named_savepoints() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE ImportIds(id INT IDENTITY(1,1) PRIMARY KEY);
        SET IDENTITY_INSERT ImportIds ON; BEGIN TRAN;
        INSERT ImportIds(id) VALUES(7); SAVE TRAN checkpointA;
        INSERT ImportIds(id) VALUES(8);").unwrap();
    let error = s.execute_batch("INSERT ImportIds(id) VALUES(9),(7)").unwrap_err();
    assert_eq!(error.number,2627);
    let out = s.execute_batch("ROLLBACK TRAN checkpointA; SELECT id FROM ImportIds").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![I(7)]])), "{out:?}");
    let out = s.execute_batch("ROLLBACK; SELECT COUNT(*) FROM ImportIds").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows==[vec![I(0)]])), "{out:?}");
}

#[test]
fn update_images_pair_the_original_and_final_stored_rowversion() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("CREATE TABLE Versions(rowid INT, k INT PRIMARY KEY, stamp ROWVERSION);
        INSERT Versions(rowid,k) VALUES(7,1),(7,2),(7,3);
        SELECT stamp FROM Versions WHERE k=2;
        UPDATE Versions SET rowid=8 OUTPUT deleted.rowid,inserted.rowid,deleted.stamp,inserted.stamp WHERE k=2;
        SELECT stamp FROM Versions WHERE k=2;").unwrap();
    let sets: Vec<_> = out.iter().filter_map(|o| match o { ExecOutput::ResultSet(r) => Some(&r.rows), _ => None }).collect();
    assert_eq!(sets.len(),3);
    assert_ne!(sets[0],sets[2]);
    assert_eq!(*sets[1],vec![vec![I(7),I(8),sets[0][0][0].clone(),sets[2][0][0].clone()]]);
    s.execute_batch("BEGIN TRAN; SAVE TRAN before_failure;").unwrap();
    assert!(s.execute_batch("UPDATE Versions SET k=1 OUTPUT deleted.k WHERE k=2").is_err());
    let out = s.execute_batch("ROLLBACK TRAN before_failure;
        UPDATE Versions SET rowid=9 OUTPUT inserted.k,deleted.rowid WHERE k=2;
        ROLLBACK; SELECT rowid FROM Versions WHERE k=2;").unwrap();
    for row in [vec![I(2),I(8)],vec![I(8)]] {
        assert!(out.iter().any(|o| matches!(o,ExecOutput::ResultSet(r) if r.rows==[row.clone()])), "{out:?}");
    }
}

#[test]
fn insert_outputs_and_trigger_images_include_stored_rowversions() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("CREATE TABLE Versions(k INT,rv ROWVERSION);
        INSERT Versions(k) OUTPUT inserted.k,inserted.rv VALUES(1);
        SELECT k,rv FROM Versions").unwrap();
    let sets: Vec<_> = out.iter().filter_map(|o| match o { ExecOutput::ResultSet(r) => Some(&r.rows), _ => None }).collect();
    assert_eq!(sets.len(),2);
    assert_eq!(sets[0],sets[1]);
    s.execute_batch("CREATE TABLE Seen(k INT,rv BINARY(8)); CREATE TABLE Returned(k INT,rv BINARY(8))").unwrap();
    s.execute_batch("CREATE TRIGGER CaptureVersions ON Versions AFTER INSERT AS BEGIN INSERT Seen SELECT k,rv FROM inserted; END").unwrap();
    s.execute_batch("CREATE PROCEDURE SupplyKeys AS BEGIN SELECT 4; END").unwrap();
    let out = s.execute_batch("INSERT Versions(k) OUTPUT inserted.k,inserted.rv INTO Returned VALUES(2),(3);
        INSERT Versions(k) EXEC SupplyKeys;
        SELECT k,rv FROM Versions WHERE k>1 ORDER BY k; SELECT k,rv FROM Seen ORDER BY k;
        SELECT k,rv FROM Returned ORDER BY k").unwrap();
    let sets: Vec<_> = out.iter().filter_map(|o| match o { ExecOutput::ResultSet(r) => Some(&r.rows), _ => None }).collect();
    assert_eq!(sets.len(),3);
    assert_eq!(sets[0].len(),3);
    assert_eq!(sets[0],sets[1]);
    assert_eq!(&sets[0][..2],sets[2]);
}

#[test]
fn generated_columns_reject_explicit_writes_before_row_selection() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE GeneratedK(id INT IDENTITY(1,1) PRIMARY KEY,k INT,rv ROWVERSION NOT NULL,twice AS k*2);
        INSERT GeneratedK(k,rv) VALUES(1,DEFAULT); CREATE TABLE OtherK(k INT)").unwrap();
    for (sql, n) in [
        ("INSERT GeneratedK(k,rv) VALUES(2,0x01)",273),
        ("INSERT GeneratedK(k,rv) SELECT 2,0x01 WHERE 1=0",273),
        ("INSERT OtherK OUTPUT inserted.k INTO GeneratedK(rv) VALUES(1)",273),
        ("UPDATE GeneratedK SET rv=0x01 WHERE k=99",272),
        ("UPDATE GeneratedK SET id=2 WHERE k=99",8102),
        ("UPDATE GeneratedK SET twice=3",271),
        ("MERGE GeneratedK AS t USING (VALUES(99)) AS s(k) ON t.k=s.k WHEN MATCHED THEN UPDATE SET rv=0x01;",272),
        ("MERGE GeneratedK AS t USING (VALUES(1)) AS s(k) ON t.k=s.k WHEN NOT MATCHED THEN INSERT(k,rv) VALUES(2,0x01);",273),
    ] {
        let err = s.execute_batch(sql).expect_err(sql);
        assert_eq!(err.number,n,"{sql}: {err:?}");
    }
    let out = s.execute_batch("SELECT k FROM GeneratedK UNION ALL SELECT k FROM OtherK").unwrap();
    assert!(out.iter().any(|o| matches!(o,ExecOutput::ResultSet(r) if r.rows==[vec![SqlValue::Int(1)]])), "{out:?}");
}

#[test]
fn rowversion_backfill_and_temporary_counters_survive_schema_changes() {
    use SqlValue::Int as I;
    let dir = std::env::temp_dir().join(format!("pql_versions_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let original = {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        let out = s.execute_batch("CREATE TABLE Stamps(k INT); INSERT Stamps VALUES(1),(2),(3);
            ALTER TABLE Stamps ADD stamp ROWVERSION NOT NULL;
            SELECT COUNT(DISTINCT stamp) FROM Stamps; SELECT k,stamp FROM Stamps ORDER BY k").unwrap();
        let sets: Vec<_> = out.into_iter().filter_map(|o| match o { ExecOutput::ResultSet(r) => Some(r.rows), _ => None }).collect();
        assert_eq!(sets[0],[vec![I(3)]]);
        assert_eq!(s.execute_batch("ALTER TABLE Stamps ADD again TIMESTAMP").unwrap_err().number,2738);
        let out = s.execute_batch("SELECT @@DBTS; CREATE TABLE #LocalStamps(k INT,rv ROWVERSION);
            INSERT #LocalStamps(k) VALUES(1),(2); SELECT COUNT(DISTINCT rv) FROM #LocalStamps;
            UPDATE #LocalStamps SET k=k+1; SELECT @@DBTS").unwrap();
        let temp: Vec<_> = out.into_iter().filter_map(|o| match o { ExecOutput::ResultSet(r) => Some(r.rows), _ => None }).collect();
        assert_eq!(temp[1],[vec![I(2)]]);
        assert_eq!(temp[0],temp[2]);
        sets[1].clone()
    };
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        let out = s.execute_batch("SELECT k,stamp FROM Stamps ORDER BY k; INSERT Stamps(k) VALUES(4);
            UPDATE Stamps SET k=k WHERE k=2; SELECT COUNT(DISTINCT stamp) FROM Stamps;
            SELECT stamp FROM Stamps WHERE k=2").unwrap();
        let sets: Vec<_> = out.into_iter().filter_map(|o| match o { ExecOutput::ResultSet(r) => Some(r.rows), _ => None }).collect();
        assert_eq!(sets[0],original);
        assert_eq!(sets[1],[vec![I(4)]]);
        assert_ne!(sets[2][0][0], original[1][1]);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rowversion_triggers_follow_key_shadowing_and_column_replacement() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("CREATE TABLE Tokens(k INT, rowid INT, unused INT, rv ROWVERSION);
        INSERT Tokens(k) VALUES(1),(2);
        SELECT k,rv FROM Tokens ORDER BY k;
        UPDATE Tokens SET k=k WHERE k=1;
        SELECT k,rv FROM Tokens ORDER BY k;
        ALTER TABLE Tokens DROP COLUMN unused;
        UPDATE Tokens SET k=k WHERE k=2;
        SELECT k,rv FROM Tokens ORDER BY k;
        ALTER TABLE Tokens DROP COLUMN RV;
        ALTER TABLE Tokens ADD rv ROWVERSION;
        SELECT COUNT(DISTINCT rv) FROM Tokens").unwrap();
    let sets: Vec<_> = out.into_iter().filter_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r.rows), _ => None,
    }).collect();
    assert_ne!(sets[0][0], sets[1][0]);
    assert_eq!(sets[0][1], sets[1][1]);
    assert_eq!(sets[1][0], sets[2][0]);
    assert_ne!(sets[1][1], sets[2][1]);
    assert_eq!(sets[3], [vec![SqlValue::Int(2)]]);
}

#[test]
fn rollback_restores_rows_without_recycling_observed_tokens() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Watermarks(k INT, rv ROWVERSION);
        INSERT Watermarks(k) VALUES(1)").unwrap();
    for rollback in ["ROLLBACK", "ROLLBACK TRAN pointA; COMMIT"] {
        let out = s.execute_batch(&format!("SELECT rv FROM Watermarks;
            BEGIN TRAN; SAVE TRAN pointA;
            UPDATE Watermarks SET k=k OUTPUT inserted.rv;
            {rollback};
            SELECT rv FROM Watermarks;
            UPDATE Watermarks SET k=k OUTPUT inserted.rv;
            SELECT rv FROM Watermarks")).unwrap();
        let tokens: Vec<_> = out.into_iter().filter_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r.rows[0][0].clone()), _ => None,
        }).collect();
        assert_eq!(tokens.len(), 5);
        assert_eq!(tokens[0], tokens[2]);
        assert_ne!(tokens[0], tokens[1]);
        assert_ne!(tokens[1], tokens[3]);
        assert_eq!(tokens[3], tokens[4]);
    }
}

#[test]
fn named_savepoints_cannot_shadow_transaction_rollback() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE RootGuard(k INT PRIMARY KEY, rv ROWVERSION)").unwrap();
    for mode in ["READ COMMITTED", "SERIALIZABLE"] {
        let out = s.execute_batch(&format!("SET TRANSACTION ISOLATION LEVEL {mode};
            BEGIN TRAN;
            INSERT RootGuard(k) VALUES(1);
            SAVE TRAN __pql_tx_root;
            INSERT RootGuard(k) VALUES(2);
            ROLLBACK TRAN __pql_tx_root;
            SELECT COUNT(*) FROM RootGuard;
            ROLLBACK;
            SELECT COUNT(*) FROM RootGuard")).unwrap();
        let sets: Vec<_> = out.into_iter().filter_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r.rows), _ => None,
        }).collect();
        assert_eq!(sets, [vec![vec![SqlValue::Int(1)]], vec![vec![SqlValue::Int(0)]]]);
    }
}

#[test]
fn select_into_copies_tokens_then_enables_generation() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE SrcStamps(k INT NOT NULL, rv ROWVERSION NOT NULL);
        INSERT SrcStamps(k) VALUES(1),(2)").unwrap();
    for dest in ["StampCopy", "#StampCopy", "##StampCopy"] {
        let out = s.execute_batch(&format!("SELECT k,rv FROM SrcStamps ORDER BY k;
            SELECT k,rv INTO {dest} FROM SrcStamps;
            SELECT k,rv FROM {dest} ORDER BY k;
            UPDATE {dest} SET k=k WHERE k=1;
            INSERT {dest}(k) VALUES(3);
            SELECT k,rv FROM {dest} ORDER BY k;
            SELECT k,rv FROM SrcStamps ORDER BY k")).unwrap();
        let sets: Vec<_> = out.into_iter().filter_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r.rows), _ => None,
        }).collect();
        assert_eq!(sets[0], sets[1], "{dest}");
        assert_eq!(sets[0], sets[3], "{dest}");
        assert_eq!(sets[2].len(), 3);
        assert_ne!(sets[1][0], sets[2][0], "{dest}");
        assert_eq!(sets[1][1], sets[2][1], "{dest}");
        assert_ne!(sets[2][0][1], sets[2][2][1], "{dest}");
    }
    let mut peer = engine.open_session("master", "sa").unwrap();
    peer.execute_batch("SELECT * FROM ##StampCopy").unwrap();
    assert_eq!(peer.execute_batch("SELECT * FROM #StampCopy").unwrap_err().number, 208);
}

#[test]
fn compound_select_into_is_a_transactional_schema_write() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("BEGIN TRAN;
        SELECT 1 AS k INTO Copies UNION ALL SELECT 2 UNION ALL SELECT 2;
        SELECT k FROM Copies ORDER BY k; ROLLBACK").unwrap();
    let sets: Vec<_> = out.into_iter().filter_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r.rows), _ => None,
    }).collect();
    assert_eq!(sets, [vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)], vec![SqlValue::Int(2)]]]);
    assert_eq!(s.execute_batch("SELECT * FROM Copies").unwrap_err().number, 208);
    assert!(s.execute_batch("SELECT 1 AS k UNION ALL SELECT 2 AS k INTO InvalidTarget").is_err());
    s.execute_batch("CREATE USER copy_reader WITHOUT LOGIN; EXECUTE AS USER='copy_reader'").unwrap();
    for sql in ["SELECT 1 AS k INTO NoGrant", "SELECT 1 AS k INTO NoGrant UNION ALL SELECT 2"] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, 262);
    }
    s.execute_batch("SELECT 1 AS k INTO #LocalCopy UNION ALL SELECT 2; SELECT k FROM #LocalCopy").unwrap();
}

#[test]
fn set_operators_keep_precedence_multiplicity_and_left_nullability() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("SELECT 1 AS k UNION ALL SELECT 1 INTERSECT SELECT 1;
        SELECT 1 AS k EXCEPT SELECT 2 INTERSECT SELECT 2;
        SELECT 1 AS k UNION SELECT 2 EXCEPT SELECT 1;
        SELECT 1 AS k UNION ALL (SELECT 2 INTERSECT SELECT 3);
        SELECT 1 AS k INTO MixedSets UNION ALL SELECT 2 INTERSECT SELECT 3;
        SELECT k FROM MixedSets;
        CREATE TABLE SetSource(a INT NOT NULL,b INT NULL);
        INSERT SetSource VALUES(1,NULL);
        SELECT a FROM SetSource EXCEPT SELECT b FROM SetSource;
        SELECT a FROM SetSource INTERSECT SELECT b FROM SetSource;
        SELECT a FROM SetSource UNION ALL SELECT b FROM SetSource").unwrap();
    let sets: Vec<_> = out.into_iter().filter_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r), _ => None,
    }).collect();
    assert_eq!(sets.len(), 8);
    assert_eq!(sets[0].rows, [vec![I(1)], vec![I(1)]]);
    for (i,k) in [(1,1),(2,2),(3,1),(4,1),(5,1)] {
        assert_eq!(sets[i].rows, [vec![I(k)]], "set {i}");
    }
    assert!(sets[6].rows.is_empty());
    assert!(!sets[5].columns[0].nullable);
    assert!(!sets[6].columns[0].nullable);
    assert!(sets[7].columns[0].nullable);
    for invalid in ["SELECT 1 EXCEPT ALL SELECT 1","SELECT 1 INTERSECT ALL SELECT 1"] {
        assert_eq!(s.execute_batch(invalid).expect_err(invalid).number,102);
    }
}

#[test]
fn select_into_identity_tracks_direct_columns_without_copying_constraints() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE IdSource(k INT IDENTITY(10,3) PRIMARY KEY, v INT);
        INSERT IdSource(v) VALUES(2),(3),(4)").unwrap();
    for (target,projection,predicate,next) in [
        ("NamedCopy","a.v,a.k AS n","",19),
        ("StarCopy","a.*","WHERE a.v<4",16),
        ("EmptyCopy","*","WHERE 1=0",10),
        ("#LocalIds","a.v,a.k AS n","",19),
    ] {
        let key = if projection.contains("AS n") { "n" } else { "k" };
        let out=s.execute_batch(&format!("SELECT {projection} INTO {target} FROM IdSource a {predicate};
            INSERT {target}(v) OUTPUT inserted.{key} VALUES(5)")).unwrap_or_else(|e| panic!("{target}: {e:?}"));
        let rows = out.into_iter().find_map(|o| match o { ExecOutput::ResultSet(r)=>Some(r.rows), _=>None }).unwrap();
        assert_eq!(rows, [vec![SqlValue::Int(next)]], "{target}");
    }
    for (name,source) in [
        ("Repeated","SELECT k AS n,k AS m INTO Repeated FROM IdSource"),
        ("Calculated","SELECT k+1 AS n INTO Calculated FROM IdSource"),
        ("Joined","SELECT a.k AS n INTO Joined FROM IdSource a JOIN IdSource b ON a.k=b.k"),
        ("Combined","SELECT k AS n INTO Combined FROM IdSource UNION ALL SELECT 9"),
    ] {
        s.execute_batch(source).unwrap();
        let values = if name=="Repeated" { "(7,7)" } else { "(7)" };
        s.execute_batch(&format!("INSERT {name} VALUES{values}")).unwrap();
    }
}

#[test]
fn select_into_identity_local_counters_survive_dml_rollback_and_reset() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("CREATE TABLE DescIds(k INT IDENTITY(20,-3), v INT);
        INSERT DescIds(v) VALUES(1),(2);
        SELECT * INTO #TempIds FROM DescIds;
        BEGIN TRAN; INSERT #TempIds(v) OUTPUT inserted.k VALUES(3); ROLLBACK;
        INSERT #TempIds(v) OUTPUT inserted.k VALUES(4);
        DBCC CHECKIDENT ('#TempIds', RESEED, 100);
        INSERT #TempIds(v) OUTPUT inserted.k VALUES(5);
        TRUNCATE TABLE #TempIds;
        INSERT #TempIds(v) OUTPUT inserted.k VALUES(6);
        INSERT DescIds(v) OUTPUT inserted.k VALUES(7)").unwrap();
    let rows: Vec<_> = out.into_iter().filter_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r.rows), _ => None,
    }).collect();
    assert_eq!(rows, [14,11,97,20,14].map(|n| vec![vec![I(n)]]));
}

#[test]
fn select_into_identity_global_uses_tempdb_even_when_object_ids_overlap() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE LocalSeed(k INT IDENTITY(10,3),v INT);
        INSERT LocalSeed(v) VALUES(1),(2);
        SELECT * INTO ##SharedSeed FROM LocalSeed;
        SELECT * INTO #PrivateSeed FROM LocalSeed").unwrap();
    let mut peer = engine.open_session("master","sa").unwrap();
    for (session, table, expected) in [
        (&mut s,"##SharedSeed",16),
        (&mut peer,"tempdb.dbo.##SharedSeed",19),
    ] {
        let out = session.execute_batch(&format!("INSERT {table}(v) OUTPUT inserted.k VALUES(8)")).unwrap();
        assert!(out.iter().any(|o| matches!(o,ExecOutput::ResultSet(r) if r.rows==[vec![I(expected)]])));
    }
    let out = s.execute_batch("INSERT ##SharedSeed(v) OUTPUT inserted.k VALUES(9);
        INSERT LocalSeed(v) OUTPUT inserted.k VALUES(5)").unwrap();
    let rows: Vec<_> = out.into_iter().filter_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r.rows), _ => None,
    }).collect();
    assert_eq!(rows,[vec![vec![I(22)]],vec![vec![I(16)]]]);
    for target in ["#PrivateSeed","##SharedSeed"] {
        assert_eq!(s.execute_batch(&format!("INSERT {target}(k,v) VALUES(42,2)")).unwrap_err().number,544);
    }
    s.execute_batch("SET IDENTITY_INSERT ##SharedSeed ON;
        INSERT ##SharedSeed(k,v) VALUES(52,8);
        SET IDENTITY_INSERT ##SharedSeed OFF").unwrap();
    let after = peer.execute_batch("INSERT ##SharedSeed(v) OUTPUT inserted.k VALUES(8)").unwrap();
    assert!(after.iter().any(|o| matches!(o, ExecOutput::ResultSet(r) if r.rows == [vec![I(55)]])));
    s.execute_batch("CREATE DATABASE NoTarget").unwrap();
    assert_eq!(s.execute_batch("INSERT NoTarget.dbo.LocalSeed(v) VALUES(99)").unwrap_err().number,208);
    let out=s.execute_batch("SELECT COUNT(*) FROM LocalSeed").unwrap();
    assert!(out.iter().any(|o| matches!(o,ExecOutput::ResultSet(r) if r.rows==[vec![I(3)]])));
}

#[test]
fn allocation_watermarks_are_retained_per_catalog() {
    use SqlValue::Int as I;
    for end in ["ROLLBACK TRAN", "ROLLBACK TRAN beforeIds; COMMIT"] {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE LocalNumbers(k INT IDENTITY(7,2),v INT);
            CREATE TABLE ##GlobalNumbers(k INT IDENTITY(100,10),v INT);
            CREATE TABLE #LocalNumbers(k INT IDENTITY(40,-3),v INT,rv ROWVERSION)").unwrap();
        let out = s.execute_batch(&format!("BEGIN TRAN; SAVE TRAN beforeIds;
            INSERT LocalNumbers(v) OUTPUT inserted.k VALUES(1);
            INSERT ##GlobalNumbers(v) OUTPUT inserted.k VALUES(1);
            INSERT #LocalNumbers(v) OUTPUT inserted.k,inserted.rv VALUES(1);
            {end};
            INSERT LocalNumbers(v) OUTPUT inserted.k VALUES(2);
            INSERT ##GlobalNumbers(v) OUTPUT inserted.k VALUES(2);
            INSERT #LocalNumbers(v) OUTPUT inserted.k,inserted.rv VALUES(2);
            SELECT COUNT(*) FROM ##GlobalNumbers;
            SELECT COUNT(*) FROM #LocalNumbers;
            SELECT COUNT(*) FROM LocalNumbers")).unwrap();
        let rows: Vec<_> = out.into_iter().filter_map(|o| match o {
            ExecOutput::ResultSet(r)=>Some(r.rows), _=>None,
        }).collect();
        assert_eq!(rows.len(), 9);
        for (set, n) in rows.iter().zip([7,100,40,9,110,37,1,1,1]) {
            assert_eq!(set[0][0], I(n), "{end} {rows:?}");
        }
        assert_ne!(rows[2][0][1], rows[5][0][1]);
    }
}

#[test]
fn identity_schema_rules_apply_before_create_and_alter() {
    use SqlValue::Int as I;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for name in ["InvalidId", "#InvalidId"] {
        for (definition, code) in [
            ("a INT IDENTITY,b BIGINT IDENTITY", 2744),
            ("a INT IDENTITY NULL", 8147),
            ("a BIT IDENTITY", 2749),
            ("a DECIMAL(5,2) IDENTITY", 2749),
        ] {
            let sql = format!("CREATE TABLE {name}({definition})");
            assert_eq!(s.execute_batch(&sql).expect_err(&sql).number,code,"{sql}");
        }
    }
    s.execute_batch("CREATE TABLE Populated(rowid INT, v INT);
        INSERT Populated VALUES(9,1),(9,2),(9,3);
        DELETE Populated WHERE v=2").unwrap();
    assert_eq!(s.execute_batch("ALTER TABLE Populated ADD k TINYINT IDENTITY(255,1)").unwrap_err().number,8115);
    // The server binds the whole batch before it adds the column.
    let add = "ALTER TABLE Populated ADD k INT IDENTITY(30,-3)";
    assert_eq!(s.execute_batch(&format!("{add}; SELECT k FROM Populated")).unwrap_err().number, 207);
    s.execute_batch(add).unwrap();
    let out = s.execute_batch("INSERT Populated(v) OUTPUT inserted.k VALUES(4);
        SELECT k FROM Populated ORDER BY k;
        SELECT k AS a,k AS b INTO PlainIds FROM Populated").unwrap();
    let sets: Vec<_> = out.into_iter().filter_map(|o| match o {
        ExecOutput::ResultSet(r)=>Some(r),_=>None,
    }).collect();
    assert_eq!(sets[0].rows,[vec![I(24)]]);
    assert_eq!(sets[1].rows,[vec![I(24)],vec![I(27)],vec![I(30)]]);
    for (sql,code) in [
        ("INSERT PlainIds VALUES(NULL,NULL)",515),
        ("ALTER TABLE Populated ADD another INT IDENTITY",2744),
        ("ALTER TABLE Populated ALTER COLUMN k INT NULL",8147),
        ("ALTER TABLE Populated ALTER COLUMN k NVARCHAR(20)",2749),
        ("UPDATE Populated SET k=0",8102),
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number,code,"{sql}");
    }
    let out=s.execute_batch("ALTER TABLE Populated DROP COLUMN k;
        ALTER TABLE Populated ADD n BIGINT IDENTITY(5,4)").unwrap();
    assert!(!out.iter().any(|o| matches!(o, ExecOutput::ResultSet(_))));
    let out = s.execute_batch("INSERT Populated(v) OUTPUT inserted.n VALUES(9)").unwrap();
    assert!(out.iter().any(|o|matches!(o,ExecOutput::ResultSet(r) if r.rows == [vec![SqlValue::BigInt(17)]])));
}

#[test]
fn identity_metadata_comes_from_bound_projection_origin() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master","sa").unwrap();
    let out=s.execute_batch(r#"CREATE TABLE Origin(k INT IDENTITY(30,2),v INT);
        INSERT Origin(v) VALUES(1);
        SELECT k,keyed.k AS alias_id,+k AS calculated,v AS k2 FROM Origin keyed;
        SELECT k FROM Origin UNION ALL SELECT 0;
        SET QUOTED_IDENTIFIER ON;
        SELECT "k",v INTO QuotedCopy FROM Origin;
        INSERT QuotedCopy(v) VALUES(2);
        SELECT * FROM QuotedCopy ORDER BY k"#).unwrap();
    let sets: Vec<_>=out.into_iter().filter_map(|o|match o {
        ExecOutput::ResultSet(r)=>Some(r),_=>None,
    }).collect();
    assert_eq!(sets[0].columns.iter().map(|c|c.is_identity).collect::<Vec<_>>(),[true,true,false,false]);
    assert!(!sets[0].columns[0].nullable);
    assert!(!sets[1].columns[0].is_identity);
    assert!(sets[2].columns[0].is_identity);
    assert_eq!(sets[2].rows[1][0],SqlValue::Int(32));
}

#[test]
fn outer_join_nullability_follows_preserved_sides() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE KeysA(k INT NOT NULL); INSERT KeysA VALUES(1),(2)").unwrap();
    for (join, expected, rows) in [
        ("LEFT", [false, true], 2),
        ("RIGHT", [true, false], 2),
        ("FULL", [true, true], 4),
        ("INNER", [false, false], 0),
    ] {
        let sql = format!("SELECT a.k AS lhs,b.k AS rhs FROM KeysA a {join} JOIN KeysA b ON a.k=b.k+9");
        let out = s.execute_batch(&sql).unwrap();
        let rs = out.iter().find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r), _ => None,
        }).unwrap();
        assert_eq!(rs.columns.iter().map(|c| c.nullable).collect::<Vec<_>>(), expected, "{join}");
        assert_eq!(rs.rows.len(), rows, "{join}");
        for row in &rs.rows {
            assert_eq!(row.iter().filter(|v| matches!(v, SqlValue::Null)).count(), 1);
        }
    }
}

#[test]
fn case_projection_accounts_for_missing_nullable_and_wider_arms() {
    use pockettsql_types::SqlType;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Arms(k INT NOT NULL, v INT NULL);
        INSERT Arms VALUES(1,4),(2,NULL)").unwrap();
    for (arm, ty, second) in [
        ("", SqlType::Int, SqlValue::Null),
        ("ELSE v", SqlType::Int, SqlValue::Null),
        ("ELSE CAST(2147483648 AS BIGINT)", SqlType::BigInt, SqlValue::BigInt(2147483648)),
    ] {
        let sql = format!("SELECT CASE WHEN k=1 THEN k {arm} END AS x FROM Arms ORDER BY k");
        let out = s.execute_batch(&sql).unwrap();
        let rs = out.iter().find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r), _ => None,
        }).unwrap();
        assert_eq!(rs.columns[0].sql_type, ty);
        assert_eq!(rs.rows[1][0], second);
        if second == SqlValue::Null {
            assert!(rs.columns[0].nullable);
        }
    }
}

#[test]
fn projection_scope_preserves_direct_identity_and_computed_wildcards() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("CREATE TABLE ScopeKeys(k INT IDENTITY, v INT NOT NULL);
        INSERT ScopeKeys(v) VALUES(5);
        SELECT a.*, b.k AS copy_k, b.k+1 AS calculated FROM ScopeKeys a JOIN ScopeKeys b ON a.k=b.k;
        CREATE TABLE ScopeCalc(k INT, doubled AS k+k);
        INSERT ScopeCalc(k) VALUES(3);
        SELECT a.* FROM ScopeCalc a JOIN ScopeCalc b ON a.k=b.k").unwrap();
    let sets: Vec<_> = out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(rs) => Some(rs), _ => None,
    }).collect();
    assert_eq!(sets[0].columns.iter().map(|c| c.is_identity).collect::<Vec<_>>(), [true,false,true,false]);
    assert_eq!(sets[1].rows, [vec![SqlValue::Int(3), SqlValue::Int(6)]]);
}

#[test]
fn derived_projection_scope_never_exposes_hidden_columns_or_loses_filters() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE ScopeData(k INT NOT NULL, hidden INT);
        INSERT ScopeData VALUES(1,10),(2,20)").unwrap();
    for sql in [
        "SELECT d.hidden FROM (SELECT k FROM ScopeData) d",
        "SELECT d.hidden FROM (SELECT k FROM ScopeData) d JOIN ScopeData b ON d.k=b.k",
        "SELECT d.k FROM (SELECT k AS x FROM ScopeData) d JOIN ScopeData b ON d.x=b.k",
        "SELECT d.k FROM (SELECT k AS x FROM ScopeData) d",
        "SELECT d.k FROM (SELECT k,missing FROM ScopeData) d",
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, 207, "{sql}");
    }
    for sql in [
        "SELECT d.* FROM (SELECT k AS x FROM ScopeData WHERE hidden=20) d",
        "SELECT d.x FROM (SELECT k AS x FROM ScopeData WHERE hidden=20) d JOIN ScopeData b ON d.x=b.k",
        "SELECT d.* FROM (SELECT k AS x FROM ScopeData WHERE hidden=20) d JOIN ScopeData b ON d.x=b.k",
        "SELECT d.x FROM (SELECT a.k AS x FROM (SELECT k FROM ScopeData WHERE k=2) a) d",
        "SELECT d.x FROM (SELECT k AS x FROM ScopeData WHERE hidden=20) d",
    ] {
        let out = s.execute_batch(sql).unwrap();
        let rs = out.iter().find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r), _ => None,
        }).unwrap();
        assert_eq!(rs.columns.len(), 1, "{sql}");
        assert_eq!(rs.columns[0].name, "x");
        assert_eq!(rs.rows, [vec![SqlValue::Int(2)]], "{sql}");
    }
}

#[test]
fn projection_scope_rejects_duplicate_exposed_names_before_join_rewriting() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Exposed(k INT); INSERT Exposed VALUES(1),(2)").unwrap();
    for (from, number) in [
        ("Exposed a JOIN Exposed A ON a.k=A.k", 1011),
        ("Exposed a, (SELECT 1 AS k) a", 1011),
        ("Exposed, Exposed AS Exposed", 1012),
        ("Exposed AS Exposed, Exposed", 1012),
        ("Exposed CROSS JOIN Exposed", 1013),
    ] {
        let sql = format!("SELECT * FROM {from}");
        let err = s.execute_batch(&sql).expect_err(&sql);
        assert_eq!((err.number, err.severity), (number, 16), "{sql}");
    }
    let out = s.execute_batch("SELECT a.k FROM Exposed a WHERE EXISTS
        (SELECT 1 FROM Exposed a WHERE a.k=2) ORDER BY a.k").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs)
        if rs.rows == [vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]])));
}

#[test]
fn projection_scope_pushdown_preserves_ambiguity_and_wildcard_ownership() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE PushKeys(k INT, tag INT);
        INSERT PushKeys VALUES(1,10),(2,20)").unwrap();
    let sql = "SELECT d.k FROM (SELECT k FROM PushKeys) d
        JOIN PushKeys b ON d.k=b.k WHERE k=1";
    assert_eq!(s.execute_batch(sql).expect_err(sql).number, 209);
    let out = s.execute_batch("SELECT d.k FROM
        (SELECT a.* FROM PushKeys a JOIN PushKeys b ON a.k=b.k) d WHERE d.k=1").unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs)
        if rs.rows == [vec![SqlValue::Int(1)]])));
}

#[test]
fn projection_scope_column_lists_rename_by_ordinal_and_validate_the_exposed_schema() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Pair(k INT, v INT); INSERT Pair VALUES(1,10),(2,20)").unwrap();
    for (sql, code) in [
        ("SELECT x.* FROM (SELECT k AS z,v AS z FROM Pair) x", 8156),
        ("SELECT x.* FROM (SELECT k,v FROM Pair) x(z,Z)", 8156),
        ("SELECT x.* FROM (SELECT k,v FROM Pair) x(z)", 8158),
        ("SELECT x.* FROM (SELECT k FROM Pair) x(z,w)", 8159),
        ("SELECT x.* FROM (SELECT k+1 FROM Pair) x", 8155),
        ("WITH x AS (SELECT k AS z,v AS z FROM Pair) SELECT * FROM x", 8156),
        ("WITH x(a) AS (SELECT k,v FROM Pair) SELECT * FROM x", 8158),
        ("SELECT * FROM (VALUES(1,2)) x(a,a)", 8156),
        ("SELECT * FROM (VALUES(1,2)) x(a)", 8158),
    ] {
        let err = s.execute_batch(sql).expect_err(sql);
        assert_eq!((err.number, err.severity), (code, 16), "{sql}");
    }
    for sql in [
        "SELECT x.* FROM (SELECT k AS z,v AS z FROM Pair) x(a,b) ORDER BY x.a",
        "WITH x(a,b) AS (SELECT k AS z,v AS z FROM Pair) SELECT * FROM x ORDER BY a",
        "SELECT x.* FROM Pair p CROSS APPLY (SELECT p.k AS z,p.v AS z) x(a,b) ORDER BY p.k",
        "SELECT x.* FROM (SELECT k+0, v+0 FROM Pair) x(a,b) ORDER BY x.a",
    ] {
        let out = s.execute_batch(sql).unwrap();
        let rs = out.iter().find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r), _ => None,
        }).unwrap();
        assert_eq!(rs.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["a","b"]);
        assert_eq!(rs.rows, [vec![SqlValue::Int(1), SqlValue::Int(10)],
            vec![SqlValue::Int(2), SqlValue::Int(20)]], "{sql}");
    }
}

#[test]
fn projection_scope_invalid_view_schema_cannot_replace_an_existing_module() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE ViewSource(k INT, v INT); INSERT ViewSource VALUES(1,10)").unwrap();
    s.execute_batch("CREATE VIEW Good(a,b) AS SELECT k AS z, v AS z FROM ViewSource").unwrap();
    for (sql, code) in [
        ("CREATE OR ALTER VIEW Good AS SELECT k AS z,v AS z FROM ViewSource",4506),
        ("CREATE OR ALTER VIEW Good(a,a) AS SELECT k,v FROM ViewSource",8156),
        ("CREATE OR ALTER VIEW Good AS SELECT k+1 FROM ViewSource",4511),
        ("CREATE OR ALTER VIEW Good(a,b) AS SELECT k FROM ViewSource",8159),
    ] {
        let err = s.execute_batch(sql).expect_err(sql);
        assert_eq!((err.number, err.severity), (code,16), "{sql}");
        let out = s.execute_batch("SELECT a,b FROM Good").unwrap();
        assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs)
            if rs.rows == [vec![SqlValue::Int(1), SqlValue::Int(10)]])));
    }
}

#[test]
fn apply_transport_is_lossless_across_values_derived_and_function_rows() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE Transport(k INT NOT NULL); INSERT Transport VALUES(1),(2)").unwrap();
    let fields = "N'__POCKETTSQL_BLOB_HEX_V1__:4142', CAST(0x0001FF AS VARBINARY(3)),
        CAST(9007199254740993 AS BIGINT), CAST(1.0000000000000002 AS FLOAT), N'a'+NCHAR(0)+N'😀'";
    s.execute_batch(&format!("CREATE FUNCTION dbo.Packed() RETURNS @r TABLE(
        t NVARCHAR(100), b VARBINARY(3), n BIGINT, f FLOAT, u NVARCHAR(30))
        AS BEGIN INSERT @r VALUES({fields}); RETURN; END")).unwrap();
    for source in [
        format!("(VALUES({fields})) x(t,b,n,f,u)"),
        format!("(SELECT {fields}) x(t,b,n,f,u)"),
        "dbo.Packed() x".to_string(),
    ] {
        let sql = format!("SELECT x.* FROM Transport a CROSS APPLY {source} WHERE a.k=1");
        let out = s.execute_batch(&sql).unwrap();
        let rs = out.iter().find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r), _ => None,
        }).unwrap();
        assert_eq!(rs.rows, [vec![
            SqlValue::String("__POCKETTSQL_BLOB_HEX_V1__:4142".into()),
            SqlValue::Binary(vec![0,1,255]), SqlValue::BigInt(9007199254740993),
            SqlValue::Float(1.0000000000000002), SqlValue::String("a\0😀".into()),
        ]], "{source}");
    }
}

#[test]
fn apply_transport_null_extension_depends_on_join_kind() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE ApplyKeys(k INT NOT NULL); INSERT ApplyKeys VALUES(1),(2)").unwrap();
    for (join, expected) in [("CROSS", false), ("OUTER", true)] {
        for source in ["(SELECT a.k AS v WHERE a.k=1) x", "(VALUES(a.k)) x(v)"] {
            let sql = format!("SELECT x.v FROM ApplyKeys a {join} APPLY {source} ORDER BY a.k");
            let out = s.execute_batch(&sql).unwrap();
            let rs = out.iter().find_map(|o| match o {
                ExecOutput::ResultSet(r) => Some(r), _ => None,
            }).unwrap();
            assert_eq!(rs.columns[0].nullable, expected, "{sql}");
            let mut rows = vec![vec![SqlValue::Int(1)]];
            if source.starts_with("(VALUES") {
                rows.push(vec![SqlValue::Int(2)]);
            } else if expected {
                rows.push(vec![SqlValue::Null]);
            }
            assert_eq!(rs.rows, rows, "{sql}");
        }
    }
}

#[test]
fn render_transport_preserves_text_binary_and_decimal_tokens_at_every_depth() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let body = "SELECT CAST(12345678901234567890.123456789 AS DECIMAL(38,9)) AS [a.v],
        0x0001FF AS b, CAST(12.3456 AS MONEY) AS m, N'__POCKETTSQL_BLOB_HEX_V1__:4142' AS t FOR JSON PATH";
    let json = r#"[{"a":{"v":12345678901234567890.123456789},"b":"AAH/","m":12.3456,"t":"__POCKETTSQL_BLOB_HEX_V1__:4142"}]"#;
    for (sql, expected) in [
        (body.to_owned(), json.to_owned()),
        (format!("SELECT ({body}) AS j"), json.to_owned()),
        (format!("SELECT ({body}) AS j FOR JSON PATH"), format!(r#"[{{"j":{json}}}]"#)),
        ("SELECT (SELECT N'__POCKETTSQL_BLOB_HEX_V1__:4142' AS t FOR XML PATH('r')) AS x".into(),
            "<r><t>__POCKETTSQL_BLOB_HEX_V1__:4142</t></r>".into()),
    ] {
        let out = s.execute_batch(&sql).unwrap();
        let rs = out.iter().find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r), _ => None,
        }).unwrap();
        assert_eq!(rs.rows, [vec![SqlValue::String(expected)]], "{sql}");
    }
    for sql in [
        "SELECT 1 AS a,2 AS [a.b] FOR JSON PATH",
        "SELECT (SELECT 1 AS [a.b],2 AS a FOR JSON PATH) AS j",
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, 13601, "{sql}");
    }
}

#[test]
fn render_transport_uses_projection_order_and_escapes_json_paths_and_values() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let body = "SELECT 7 AS z,N'a/b' AS [d.z/k],1 AS [d.a],3 AS [d.e.f],4 AS [d.g],5 AS a
        FOR JSON PATH, ROOT('r/t')";
    let expected = r#"{"r\/t":[{"z":7,"d":{"z\/k":"a\/b","a":1,"e":{"f":3},"g":4},"a":5}]}"#;
    for sql in [body.to_owned(), format!("SELECT ({body}) AS j")] {
        let out = s.execute_batch(&sql).unwrap();
        let rs = out.iter().find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r), _ => None,
        }).unwrap();
        assert_eq!(rs.rows, [vec![SqlValue::String(expected.into())]], "{sql}");
    }
}

#[test]
fn json_path_contract_preserves_lexemes_key_order_and_first_matching_member() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let sql = r#"SELECT
        JSON_VALUE(N'{"k":12345678901234567890.1234567890,"k":3}', '$.k'),
        JSON_VALUE(N'{"a.b":[0,{"k":1.2300e+03}]}', '$."a.b"[1].k'),
        JSON_QUERY(N'{"a":[ { "z": 1.000, "a": 2 } ]}', '$.a[0]'),
        JSON_VALUE(JSON_MODIFY(N'{"a.b":1}', '$."a.b"', 42), '$."a.b"'),
        JSON_VALUE(N'{"key":1,"Key":2}', '$.Key')"#;
    let out = s.execute_batch(sql).unwrap();
    let rs = out.iter().find_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r), _ => None,
    }).unwrap();
    assert_eq!(rs.rows, [vec![
        SqlValue::String("12345678901234567890.1234567890".into()),
        SqlValue::String("1.2300e+03".into()),
        SqlValue::String(r#"{ "z": 1.000, "a": 2 }"#.into()),
        SqlValue::String("42".into()), SqlValue::String("2".into()),
    ]]);
}

#[test]
fn json_path_contract_validates_missing_suffixes_and_utf16_scalar_capacity() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for (sql, code) in [
        ("SELECT JSON_VALUE('{}','$.missing[0')",13607),
        ("SELECT JSON_VALUE('[1]','$[0')",13607),
        ("SELECT JSON_VALUE('{}','$.')",13607),
        ("SELECT JSON_VALUE('{}','strict $.k')",13608),
        ("SELECT JSON_VALUE('{}','strict $')",13623),
        ("SELECT JSON_QUERY('[1]','strict $[0]')",13624),
        ("SELECT JSON_MODIFY('[1]', '$[0', 9)",13607),
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number,code,"{sql}");
    }
    let at = "😀".repeat(2000);
    let sql = format!(r#"SELECT JSON_VALUE(N'["{at}"]','$[0]'),JSON_VALUE(N'["{at}x"]','$[0]')"#);
    let out = s.execute_batch(&sql).unwrap();
    assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs)
        if rs.rows == [vec![SqlValue::String(at.clone()), SqlValue::Null]])));
    let sql = format!(r#"SELECT JSON_VALUE(N'["{at}x"]','strict $[0]')"#);
    assert_eq!(s.execute_batch(&sql).unwrap_err().number,13625);
}

#[test]
fn json_path_contract_openjson_keeps_duplicates_lexemes_and_long_typed_cells() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let long = "😀".repeat(2001);
    let sql = format!(r#"SELECT [key],value,[type] FROM OPENJSON(N'{{"x":12345678901234567890.123456789,"x":2.00}}') ORDER BY value;
        SELECT [a.b],textval FROM OPENJSON(N'[{{"a.b":12345678901234567890.123456789,"textval":"{long}"}}]')
        WITH ([a.b] DECIMAL(38,9), textval NVARCHAR(MAX));
        SELECT v FROM OPENJSON(N'[12345678901234567890.123456789]') WITH (v DECIMAL(38,9) '$')"#);
    let out = s.execute_batch(&sql).unwrap();
    let sets: Vec<_> = out.iter().filter_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r), _ => None,
    }).collect();
    let exact = "12345678901234567890.123456789";
    assert_eq!(sets[0].rows, [vec![SqlValue::String("x".into()),SqlValue::String(exact.into()),SqlValue::TinyInt(2)],
        vec![SqlValue::String("x".into()),SqlValue::String("2.00".into()),SqlValue::TinyInt(2)]]);
    let number = SqlValue::Decimal(pockettsql_types::SqlDecimal::parse(exact).unwrap());
    assert_eq!(sets[1].rows, [vec![number.clone(),SqlValue::String(long)]]);
    assert_eq!(sets[2].rows, [vec![number]]);
}

#[test]
fn json_path_contract_modify_preserves_unrelated_tokens_and_duplicate_members() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch(r#"SELECT
        JSON_MODIFY(N'{"z":12345678901234567890.123456789,"a":1,"z":2}', '$.a', 3),
        JSON_MODIFY(N'{"z":1,"z":2,"x":1.2300e+03}', '$.z', NULL),
        JSON_MODIFY(N'{"a.b":[{"s":"😀"}]}', 'append $."a.b"', CAST(9.123 AS DECIMAL(10,3))),
        JSON_MODIFY(N'{}', '$.b', CAST(1 AS BIT)),
        JSON_MODIFY(N'{"a":{"x":1},"b":99}', '$.a.x', JSON_QUERY(N'{"v":12345678901234567890.123456789}'))"#).unwrap();
    let rs = out.iter().find_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r), _ => None,
    }).unwrap();
    let expected = [
        r#"{"z":12345678901234567890.123456789,"a":3,"z":2}"#,
        r#"{"z":2,"x":1.2300e+03}"#,
        r#"{"a.b":[{"s":"😀"},9.123]}"#,
        r#"{"b":true}"#,
        r#"{"a":{"x":{"v":12345678901234567890.123456789}},"b":99}"#,
    ];
    assert_eq!(rs.rows, [expected.into_iter().map(|s| SqlValue::String(s.into())).collect::<Vec<_>>()]);
}

#[test]
fn utc_unique_keys_survive_reopen_and_reject_equivalent_offsets() {
    let dir = std::env::temp_dir().join(format!("pql_utc_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(
            "CREATE TABLE DeviceLog(id INT PRIMARY KEY, device INT, stamp DATETIMEOFFSET(7) NOT NULL);
             CREATE UNIQUE INDEX clock_key ON DeviceLog(device,stamp DESC);
             INSERT DeviceLog VALUES(1,5,'2024-01-01T00:00:00+02:00'),(2,5,'2023-12-31T22:00:00.0000001+00:00');"
        ).unwrap();
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        let err = s.execute_batch("INSERT DeviceLog VALUES(3,5,'2023-12-31T22:00:00+00:00')").unwrap_err();
        assert_eq!(err.number,2601);
        s.execute_batch("INSERT DeviceLog VALUES(3,6,'2023-12-31T22:00:00+00:00')").unwrap();
        let out = s.execute_batch("SELECT id FROM DeviceLog WHERE device=5 ORDER BY stamp DESC").unwrap();
        let ExecOutput::ResultSet(rs) = &out[0] else { panic!("missing rows") };
        assert_eq!(rs.rows,[vec![SqlValue::Int(2)],vec![SqlValue::Int(1)]]);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_utc_unique_upgrade_is_atomic_and_idempotent() {
    for (conflict, orphan) in [(false, false), (true, false), (false, true)] {
        let dir = std::env::temp_dir().join(format!("pql_legacy_utc_{}_{}_{orphan}", std::process::id(), conflict));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("master.db");
        {
            let engine = Engine::new(Instance::open_dir(&dir).unwrap());
            let mut s = engine.open_session("master", "sa").unwrap();
            s.execute_batch("CREATE TABLE Clock(id INT IDENTITY(1,1) PRIMARY KEY, stamp DATETIMEOFFSET(7) NOT NULL);
                CREATE UNIQUE INDEX clock_key ON Clock(stamp)").unwrap();
        }
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(r#"DROP TABLE "dbo__clock";
                CREATE TABLE "dbo__clock" ("id" INTEGER PRIMARY KEY AUTOINCREMENT, "stamp" TEXT NOT NULL);
                CREATE UNIQUE INDEX clock_key ON "dbo__clock"("stamp");
                INSERT INTO dbo__clock VALUES(1,'2024-01-01 00:00:00.0000000 +02:00'),(90,'2024-01-03 00:00:00.0000000 +02:00');
                DELETE FROM dbo__clock WHERE id=90;
                CREATE TABLE readings(clock_id INTEGER REFERENCES dbo__clock(id) ON DELETE CASCADE, value INTEGER);
                INSERT INTO readings VALUES(1,42);"#).unwrap();
            if orphan {
                db.execute_batch("PRAGMA foreign_keys=OFF; INSERT INTO readings VALUES(90,99)").unwrap();
            }
            if conflict {
                db.execute("INSERT INTO dbo__clock VALUES(2,'2023-12-31 22:00:00.0000000 +00:00')", []).unwrap();
            }
        }
        if conflict || orphan {
            let err = Instance::open_dir(&dir).err().expect("unsafe legacy migration");
            assert!(err.message.to_lowercase().contains("dbo__clock"), "{err:?}");
            let db = rusqlite::Connection::open(&path).unwrap();
            let total: i64 = db.query_row("SELECT count(*) FROM dbo__clock", [], |r| r.get(0)).unwrap();
            assert_eq!(total, if orphan { 1 } else { 2 });
            let sql: String = db.query_row("SELECT sql FROM sqlite_master WHERE name='dbo__clock'", [], |r| r.get(0)).unwrap();
            assert!(!sql.contains("DateTimeOffset_UTC"));
        } else {
            drop(Instance::open_dir(&dir).unwrap());
            let engine = Engine::new(Instance::open_dir(&dir).unwrap());
            let mut s = engine.open_session("master", "sa").unwrap();
            s.execute_batch("INSERT Clock(stamp) VALUES('2024-01-02T00:00:00+00:00')").unwrap();
            let out = s.execute_batch("SELECT id FROM Clock ORDER BY id").unwrap();
            let ExecOutput::ResultSet(rs) = &out[0] else { panic!("missing rows") };
            assert_eq!(rs.rows, [vec![SqlValue::Int(1)], vec![SqlValue::Int(91)]]);
            assert_eq!(s.execute_batch("INSERT Clock(stamp) VALUES('2023-12-31T22:00:00+00:00')").unwrap_err().number, 2601);
        }
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            let rows: Vec<(i64, i64)> = db.prepare("SELECT clock_id,value FROM readings ORDER BY clock_id").unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
            assert_eq!(rows, if orphan { vec![(1,42),(90,99)] } else { vec![(1,42)] });
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn explicit_schema_never_redirects_external_writes_to_dbo() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE DATABASE RemoteDb").unwrap();
    s.execute_batch("USE RemoteDb; CREATE TABLE dbo.Target(id INT); INSERT dbo.Target VALUES (7)")
        .unwrap();
    for db in ["RemoteDb", "master"] {
        s.execute_batch(&format!("USE {db}")).unwrap();
        for stmt in [
            "INSERT RemoteDb.absent.Target VALUES (1)",
            "UPDATE RemoteDb.absent.Target SET id=99",
            "DELETE FROM RemoteDb.absent.Target",
            "SELECT * FROM RemoteDb.absent.Target",
        ] {
            let err = s.execute_batch(stmt).unwrap_err();
            assert_eq!(err.number, 208, "{db}: {stmt}: {err}");
        }
        let result = s
            .execute_batch("SELECT id FROM RemoteDb.dbo.Target")
            .unwrap();
        let ExecOutput::ResultSet(set) = &result[0] else {
            panic!()
        };
        assert_eq!(set.rows, vec![vec![SqlValue::Int(7)]]);
    }
}

#[test]
fn local_ddl_cannot_strip_a_database_qualifier() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE DATABASE Elsewhere").unwrap();
    s.execute_batch("CREATE TABLE dbo.T(id INT); INSERT dbo.T VALUES (7); CREATE TABLE dbo.KeepMe(id INT)").unwrap();
    for stmt in [
        "TRUNCATE TABLE Elsewhere.dbo.T",
        "DROP TABLE Elsewhere.dbo.T",
        "ALTER TABLE Elsewhere.dbo.T ADD extra INT",
        "CREATE INDEX Bad ON Elsewhere.dbo.T(id)",
        "DROP TABLE dbo.KeepMe, Elsewhere.dbo.T",
    ] {
        assert!(s.execute_batch(stmt).is_err(), "{stmt}");
        let result = s.execute_batch("SELECT * FROM dbo.T").unwrap();
        let ExecOutput::ResultSet(set) = &result[0] else { panic!() };
        assert_eq!(set.rows, vec![vec![SqlValue::Int(7)]], "{stmt}");
        s.execute_batch("SELECT * FROM dbo.KeepMe").unwrap();
        assert!(s.execute_batch("SELECT * FROM dbo.Bad").is_err());
    }
    for stmt in ["CREATE TABLE Elsewhere.dbo.Made(id INT)", "SELECT 1 AS id INTO Elsewhere.dbo.Copied"] {
        s.execute_batch(stmt).unwrap();
    }
    for name in ["Made", "Copied"] {
        assert_eq!(s.execute_batch(&format!("SELECT * FROM dbo.{name}")).unwrap_err().number, 208);
        s.execute_batch(&format!("SELECT * FROM Elsewhere.dbo.{name}")).unwrap();
    }
    s.execute_batch("TRUNCATE TABLE master.dbo.T").unwrap();
}

#[test]
fn synonym_target_preserves_delimited_identifier_boundaries() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE dbo.[dbo.Target](i INT); CREATE TABLE dbo.Target(i INT); INSERT dbo.Target VALUES(99)").unwrap();
    s.execute_batch("CREATE SYNONYM dbo.AliasOne FOR [dbo.Target]").unwrap();
    s.execute_batch("INSERT dbo.AliasOne VALUES (8)").unwrap();
    for (target, expected) in [("dbo.Target",99), ("dbo.[dbo.Target]",8), ("dbo.AliasOne",8)] {
        let result = s.execute_batch(&format!("SELECT i FROM {target}")).unwrap();
        let ExecOutput::ResultSet(set) = &result[0] else { panic!() };
        assert_eq!(set.rows,vec![vec![SqlValue::Int(expected)]],"{target}");
    }
    s.execute_batch("CREATE TABLE dbo.[part.one]]two](i INT); INSERT dbo.[part.one]]two] VALUES(42)").unwrap();
    s.execute_batch("CREATE SYNONYM dbo.AliasTwo FOR dbo.[part.one]]two]").unwrap();
    let result = s.execute_batch("SELECT i FROM dbo.AliasTwo").unwrap();
    let ExecOutput::ResultSet(set) = &result[0] else { panic!() };
    assert_eq!(set.rows,vec![vec![SqlValue::Int(42)]]);
}

#[test]
fn scalar_subqueries_enforce_cardinality_before_writes() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE ScalarSource(k INT,v INT);
        INSERT ScalarSource VALUES(1,8),(2,NULL),(2,9);
        CREATE TABLE ScalarSink(k INT,v INT);
        INSERT ScalarSink VALUES(1,5),(2,6)").unwrap();
    for sql in [
        "SELECT (SELECT v FROM ScalarSource WHERE k=2)",
        "SELECT (SELECT NULL UNION ALL SELECT NULL)",
        "SELECT k FROM ScalarSink WHERE v=(SELECT v FROM ScalarSource)",
        "SELECT TOP ((SELECT v FROM ScalarSource)) k FROM ScalarSink",
        "SELECT k FROM ScalarSink ORDER BY k OFFSET (SELECT v FROM ScalarSource) ROWS",
        "UPDATE ScalarSink SET v=(SELECT a.v FROM ScalarSource a WHERE a.k=ScalarSink.k)",
        "INSERT ScalarSink VALUES(3,(SELECT v FROM ScalarSource))",
    ] {
        assert_eq!(s.execute_batch(sql).expect_err(sql).number, 512, "{sql}");
    }
    assert_eq!(s.execute_batch("SELECT (SELECT k,v FROM ScalarSource WHERE k=1)").unwrap_err().number,116);
    let out = s.execute_batch("SELECT k,v,(SELECT TOP (1) a.v FROM ScalarSource a WHERE a.k=b.k ORDER BY a.v DESC),
        (SELECT v FROM ScalarSource WHERE k=0) FROM ScalarSink b ORDER BY k").unwrap();
    use SqlValue::{Int as I, Null as N};
    assert!(matches!(&out[0], ExecOutput::ResultSet(rs) if rs.rows == vec![vec![I(1),I(5),I(8),N],vec![I(2),I(6),I(9),N]]), "{out:?}");
}

#[test]
fn quantified_sources_do_not_shadow_outer_rows() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let out = s.execute_batch("CREATE TABLE OuterValues(__item INT);
        INSERT OuterValues VALUES (1),(2),(NULL);
        SELECT __item FROM OuterValues AS __quantified
        WHERE __quantified.__item = ANY (SELECT 2) ORDER BY __item").unwrap();
    assert!(out.iter().any(|o| matches!(o,ExecOutput::ResultSet(rs) if rs.rows == vec![vec![SqlValue::Int(2)]])), "{out:?}");
    let out = s.execute_batch("DELETE __quantified FROM OuterValues AS __quantified
        WHERE __quantified.__item = ANY (SELECT 2);
        SELECT __item FROM OuterValues ORDER BY __item").unwrap();
    assert!(out.iter().any(|o| matches!(o,ExecOutput::ResultSet(rs) if rs.rows == vec![vec![SqlValue::Null],vec![SqlValue::Int(1)]])), "{out:?}");
}

#[test]
fn numeric_predicates_share_approximate_precedence() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE NumericKeys(d DECIMAL(24,4),f FLOAT,r REAL);
        INSERT NumericKeys VALUES(9007199254740993,9007199254740992,16777216)").unwrap();
    for pred in [
        "d = ANY (SELECT f FROM NumericKeys)",
        "f IN (SELECT d FROM NumericKeys)",
        "f IN (SELECT f FROM NumericKeys WHERE d=f)",
        "f IN (SELECT f FROM NumericKeys WHERE r=16777217)",
        "CAST(16777217 AS REAL) IN (SELECT r FROM NumericKeys)",
        "CASE WHEN f IS NULL THEN r ELSE 16777217 END = 16777216",
        "d = f",
        "d IS NOT DISTINCT FROM f",
        "d <> CAST(9007199254740992 AS DECIMAL(24,4))",
        "CAST(16777217 AS REAL) = CAST(16777216 AS REAL)",
        "d BETWEEN f AND f",
        "d IN (f)",
        "CASE d WHEN f THEN 1 ELSE 0 END = 1",
        "16777217 = r",
        "16777217 = ALL (SELECT r FROM NumericKeys)",
        "9007199254740993 = CAST(9007199254740992 AS FLOAT)",
    ] {
        let sql = format!("SELECT 1 FROM NumericKeys WHERE {pred}");
        let out = s.execute_batch(&sql).unwrap();
        assert!(matches!(&out[0],ExecOutput::ResultSet(rs) if rs.rows.len()==1), "{pred}: {out:?}");
    }
}

#[test]
fn variant_unique_keys_preserve_family_equality_across_nulls_and_reopen() {
    let dir = std::env::temp_dir().join(format!("pql_variant_unique_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE Bag(a int NULL,v sql_variant NULL);
            CREATE UNIQUE INDEX uq_bag ON Bag(a,v);
            INSERT Bag VALUES(NULL,2); INSERT Bag VALUES(1,2)").unwrap();
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        for a in ["NULL", "1"] {
            let err = s.execute_batch(&format!("INSERT Bag VALUES({a},CAST(2 AS bigint))")).unwrap_err();
            assert_eq!((err.number,err.severity,err.state),(2601,14,1));
        }
        s.execute_batch("INSERT Bag VALUES(NULL,CAST(2 AS float))").unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_variant_upgrade_preserves_keys_or_rolls_back_the_whole_catalog() {
    for case in ["clean", "duplicate", "malformed", "null_guard"] {
        let dir = std::env::temp_dir().join(format!("pql_variant_upgrade_{}_{case}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("master.db");
        {
            let engine = Engine::new(Instance::open_dir(&dir).unwrap());
            let mut s = engine.open_session("master","sa").unwrap();
            s.execute_batch("CREATE TABLE Early(v sql_variant NOT NULL);
                CREATE TABLE Later(a int NULL,v sql_variant NULL);
                CREATE UNIQUE INDEX uq_later ON Later(a,v)").unwrap();
        }
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(r#"DROP TABLE dbo__early;
                DROP TABLE dbo__later;
                CREATE TABLE "dbo__early" ("v" TEXT NOT NULL);
                INSERT INTO dbo__early VALUES('{"t":"INT","v":"7"}');
                CREATE TABLE "dbo__later" ("a" INTEGER, "v" TEXT);
                CREATE UNIQUE INDEX uq_later ON dbo__later(a,v);
                CREATE UNIQUE INDEX "__ix_null_123_uq_later" ON "dbo__later" (("a" IS NULL), IFNULL("a", 0), ("v" IS NULL), IFNULL("v", 0)) WHERE ("a" IS NULL OR "v" IS NULL);
                INSERT INTO dbo__later VALUES(1,'{"t":"INT","v":"2"}'),(NULL,'{"t":"INT","v":"2"}');"#).unwrap();
            match case {
                "duplicate" => db.execute_batch(r#"INSERT INTO dbo__later VALUES(1,'{"t":"BIGINT","v":"2"}')"#).unwrap(),
                "null_guard" => db.execute_batch(r#"INSERT INTO dbo__later VALUES(NULL,'{"t":"BIGINT","v":"2"}')"#).unwrap(),
                "malformed" => db.execute_batch("INSERT INTO dbo__later VALUES(2,'broken')").unwrap(),
                _ => {}
            }
        }
        if case == "clean" {
            for _ in 0..2 {
                let engine = Engine::new(Instance::open_dir(&dir).unwrap());
                let mut s = engine.open_session("master","sa").unwrap();
                for a in ["NULL", "1"] {
                    let e = s.execute_batch(&format!("INSERT Later VALUES({a}, CAST(2 AS bigint))")).unwrap_err();
                    assert_eq!(e.number,2601);
                }
            }
        } else {
            let err = Instance::open_dir(&dir).err().expect("unsafe upgrade succeeded");
            assert!(err.message.contains("dbo__later"),"{err:?}");
            let db = rusqlite::Connection::open(&path).unwrap();
            let changes:i64 = db.query_row("SELECT count(*) FROM sqlite_master WHERE tbl_name IN ('dbo__early','dbo__later') AND sql LIKE '%TSQL_VARIANT%'",[],|r|r.get(0)).unwrap();
            assert_eq!(changes,0);
            let rows:i64 = db.query_row("SELECT count(*) FROM dbo__later",[],|r|r.get(0)).unwrap();
            assert_eq!(rows,3);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn filegroup_variant_keys_upgrade_together_before_writes() {
    let dir = std::env::temp_dir().join(format!("pql_fg_variant_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE DATABASE ShardDb").unwrap();
        s.execute_batch("USE ShardDb; CREATE TABLE Early(v sql_variant) ON FG_ALPHA;
            CREATE TABLE Later(v sql_variant) ON FG_BETA;").unwrap();
    }
    let alpha = dir.join("sharddb__fg_fg_alpha.db");
    let beta = dir.join("sharddb__fg_fg_beta.db");
    for (path, table) in [(&alpha, "dbo__early"), (&beta, "dbo__later")] {
        assert!(path.exists());
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(&format!(r#"DROP TABLE {table};
            CREATE TABLE "{table}" ("v" TEXT);
            CREATE UNIQUE INDEX ux ON {table}(v);
            CREATE UNIQUE INDEX "__ix_null_test" ON "{table}" (IFNULL("v", 0)) WHERE "v" IS NULL;
            CREATE TABLE audit(n INTEGER);
            CREATE TRIGGER log_insert AFTER INSERT ON {table} BEGIN INSERT INTO audit VALUES(1); END;
            INSERT INTO {table} VALUES('{{"t":"INT","v":"2"}}');"#)).unwrap();
    }
    let open = || {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        engine.open_session("ShardDb", "sa").map(|_| ())
    };
    {
        let db = rusqlite::Connection::open(&beta).unwrap();
        db.execute_batch(r#"INSERT INTO dbo__later VALUES('{"t":"BIGINT","v":"2"}')"#).unwrap();
    }
    let upgraded = |path: &std::path::Path| {
        let db = rusqlite::Connection::open(path).unwrap();
        db.query_row("SELECT sql LIKE '%TSQL_VARIANT%' FROM sqlite_master WHERE name IN ('dbo__early','dbo__later')", [], |r| r.get::<_, bool>(0)).unwrap()
    };
    assert!(open().unwrap_err().message.contains("UNIQUE"));
    assert!(!upgraded(&alpha));
    {
        let db = rusqlite::Connection::open(&beta).unwrap();
        db.execute_batch("DELETE FROM dbo__later WHERE rowid=2").unwrap();
    }
    open().unwrap();
    open().unwrap();
    assert!(upgraded(&alpha) && upgraded(&beta));
    for path in [&alpha, &beta] {
        let db = rusqlite::Connection::open(path).unwrap();
        let count: i32 = db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('ux','log_insert')
             OR (name='__ix_null_test' AND sql LIKE '%TSQL_VARIANT%')",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(count, 3);
        let writes: i32 = db.query_row("SELECT count(*) FROM audit", [], |r| r.get(0)).unwrap();
        assert_eq!(writes, if path == &alpha { 1 } else { 2 });
    }
    std::fs::remove_file(&beta).unwrap();
    assert!(open().is_err());
    assert!(!beta.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn filegroup_constraint_errors_identify_the_catalog_object() {
    let dir = std::env::temp_dir().join(format!("pql_fg_error_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE DATABASE ShardDb").unwrap();
        s.execute_batch("USE ShardDb; CREATE TABLE Items(id INT PRIMARY KEY, sku INT NOT NULL) ON FG_ALPHA;
            CREATE UNIQUE INDEX ux_items ON Items(sku);
            INSERT Items VALUES(1,10)").unwrap();
        for (values, number) in [("2,10", 2601), ("1,20", 2627)] {
            let err = s.execute_batch(&format!("INSERT Items VALUES({values})")).unwrap_err();
            assert_eq!((err.number, err.severity, err.state), (number, 14, 1), "{err:?}");
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn duplicate_key_diagnostics_do_not_invent_values_from_other_rows_or_metadata() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE DupKeys(k NVARCHAR(30) NULL, n INT NULL,
        CONSTRAINT UQ_DupKeys UNIQUE(k,n)); INSERT DupKeys VALUES(NULL,7)").unwrap();
    let err = s.execute_batch("INSERT DupKeys VALUES(N'valid',8),(NULL,7)").unwrap_err();
    assert_eq!(err.number, 2627);
    assert!(err.message.contains("UQ_DupKeys"), "{err:?}");
    assert!(!err.message.contains("valid"), "{err:?}");
    let err = s.execute_batch("INSERT DupKeys VALUES(NULL,7)").unwrap_err();
    assert!(err.message.ends_with("(<NULL>, 7)."), "{err:?}");
}

#[test]
fn competing_duplicate_batches_keep_identity_prefixes_across_restart() {
    let dir = std::env::temp_dir().join(format!("pql_identity_prefix_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let db = Instance::open_dir(&dir).unwrap();
        let mut setup = Engine::new(db.clone()).open_session("master", "sa").unwrap();
        setup.execute_batch("CREATE TABLE Tickets(id INT IDENTITY PRIMARY KEY, k INT UNIQUE);
            INSERT Tickets(k) VALUES(0)").unwrap();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for worker in 0..2 {
                let db = db.clone();
                let start = &start;
                scope.spawn(move || {
                    let mut writer = Engine::new(db).open_session("master", "sa").unwrap();
                    start.wait();
                    for i in 1..=20 {
                        let k = worker * 20 + i;
                        let err = writer.execute_batch(&format!(
                            "INSERT Tickets(k) VALUES(-{k}),(0),(1000)"
                        )).unwrap_err();
                        assert_eq!(err.number, 2627, "{err:?}");
                        assert!(err.message.ends_with("(0)."), "{err:?}");
                        writer.execute_batch(&format!("INSERT Tickets(k) VALUES({k})")).unwrap();
                    }
                });
            }
        });
    }
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        // One seed, forty two-row attempts and forty successful inserts.
        let out = s.execute_batch("INSERT Tickets(k) VALUES(41);
            SELECT COUNT(*),MIN(k),MAX(id) FROM Tickets").unwrap();
        assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs)
            if rs.rows == vec![vec![SqlValue::Int(42),SqlValue::Int(0),SqlValue::Int(122)]])), "{out:?}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn detached_group_commit_errors_restore_catalog_access() {
    use pockettsql_engine::{CompiledDmlOutcome, FastRpcVal};
    let dir = std::env::temp_dir().join(format!("pql_pending_conflict_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&dir).unwrap());
        engine.open_session("master", "sa").unwrap().execute_batch(
            "CREATE TABLE Queued(k INT NOT NULL CONSTRAINT UQ_Q UNIQUE); INSERT Queued VALUES(7)"
        ).unwrap();
        engine.metrics().active_connections.store(2, std::sync::atomic::Ordering::Relaxed);
        let mut s = engine.open_session("master","sa").unwrap();
        let outcome = s.execute_compiled_dml_fast("INSERT Queued VALUES(@k)", "@k int", &[("@k",FastRpcVal::Int(7))]).unwrap();
        let pending = outcome.expect("compiled insert");
        assert!(matches!(pending, CompiledDmlOutcome::Pending { .. }));
        s.detach_shard_conn_if_clean();
        let err = s.complete_compiled_dml(pending).await.unwrap_err();
        assert!(err.message.ends_with("(7)."),"{err:?}");
        assert_eq!(err.number,2627,"{err:?}");
        assert!(err.message.contains("UQ_Q"),"{err:?}");
        s.attach_shard_conn().unwrap();
        s.execute_batch("INSERT Queued VALUES(8)").unwrap();
    }
    pockettsql_engine::clear_shard_conn_pool();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn backfill_uses_an_unshadowed_row_identifier_in_both_tables() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    for (table, existing, added) in [
        ("FirstAlias", "id", "rowid"),
        ("SecondAlias", "rowid", "_rowid_"),
    ] {
        s.execute_batch(&format!(
            "CREATE TABLE {table}({existing} int PRIMARY KEY);
             INSERT {table} VALUES(31),(42);
             ALTER TABLE {table} ADD {added} int NOT NULL DEFAULT (7+2);
             INSERT {table}({existing}) VALUES(53)"
        )).unwrap();
        let result = s.execute_batch(&format!(
            "SELECT {existing},{added} FROM {table} ORDER BY {existing}"
        )).unwrap();
        let expected = [31, 42, 53].map(|id| vec![SqlValue::Int(id), SqlValue::Int(9)]);
        assert!(result.iter().any(|out| matches!(out, ExecOutput::ResultSet(rs) if rs.rows == expected)), "{result:?}");
    }
}
