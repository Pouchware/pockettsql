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
