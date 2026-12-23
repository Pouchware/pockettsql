//! The common type of two values, measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::{ExecOutput, SqlValue};

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

fn rows(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let sets = out.iter().filter_map(|o| if let ExecOutput::ResultSet(set) = o { Some(&set.rows) } else { None });
    sets.flatten().map(|row| row.iter().map(SqlValue::to_display_string).collect::<Vec<_>>().join("|")).collect()
}

fn error(session: &mut Session, sql: &str) -> i32 {
    session.execute_batch(sql).expect_err(sql).number
}

fn variants() -> Session {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.vx(i int, v sql_variant)").unwrap();
    for row in ["1, 5", "2, 'x'", "3, NULL"] {
        s.execute_batch(&format!("INSERT dbo.vx VALUES ({row})")).unwrap();
    }
    s
}

#[test]
fn a_variant_outranks_the_other_values() {
    let mut s = variants();
    let types = "CAST(SQL_VARIANT_PROPERTY(CASE WHEN i = 1 THEN i ELSE v END, 'BaseType') AS varchar(9)),
        CAST(SQL_VARIANT_PROPERTY(COALESCE(v, 'q'), 'BaseType') AS varchar(9))";
    assert_eq!(rows(&mut s, &format!("SELECT {types} FROM dbo.vx ORDER BY i")), ["int|int", "varchar|varchar", "NULL|varchar"]);
    assert_eq!(rows(&mut s, "SELECT CAST(b AS varchar(9)) FROM (VALUES (1, 'z'), (2, CAST(2 AS sql_variant))) t(a, b) ORDER BY a"), ["z", "2"]);
    assert_eq!(rows(&mut s, "SELECT CAST(GREATEST(v, 3) AS varchar(9)), CAST(LEAST(v, 3) AS varchar(9)) FROM dbo.vx ORDER BY i"),
        ["5|3", "3|x", "3|3"]);
}

#[test]
fn set_operators_compare_variants_by_value() {
    let mut s = variants();
    assert_eq!(rows(&mut s, "SELECT CAST(v AS varchar(9)) FROM (SELECT v FROM dbo.vx UNION SELECT 5 UNION SELECT 'x') q ORDER BY v"),
        ["NULL", "x", "5"]);
    assert_eq!(rows(&mut s, "SELECT CAST(v AS varchar(9)) FROM (SELECT 5 AS v INTERSECT SELECT v FROM dbo.vx) q"), ["5"]);
}

#[test]
fn a_guid_outranks_text() {
    let mut s = session();
    let declare = "DECLARE @g uniqueidentifier = '6F9619FF-8B86-D011-B42D-00C04FC964FF', @c varchar(40) = '6f9619ff-8b86-d011-b42d-00c04fc964ff', @x varchar(4) = 'x';";
    assert_eq!(rows(&mut s, &format!("{declare} SELECT COUNT(*) FROM (SELECT @c AS a UNION SELECT @g) q")), ["1"]);
    assert_eq!(rows(&mut s, &format!("{declare} SELECT DATALENGTH(COALESCE(@c, @g))")), ["16"]);
    assert_eq!(error(&mut s, &format!("{declare} SELECT COALESCE(@x, @g)")), 8169);
}

#[test]
fn dates_and_numbers() {
    let mut s = session();
    let declare = "DECLARE @d datetime = '2024-02-29T10:11:12.347', @t datetime2(1) = '2024-02-29', @b bigint = 5000000000, @m smallint = -3, @s smalldatetime = '2024-02-29';";
    let one = |s: &mut Session, e: &str| rows(s, &format!("{declare} SELECT {e}")).remove(0);
    assert_eq!(one(&mut s, "CONVERT(varchar(30), 1 - @d, 121)"), "1775-11-03 13:48:47.653");
    assert_eq!(one(&mut s, "CONVERT(varchar(30), COALESCE(@d, @t), 121)"), "2024-02-29 10:11:12.347");
    assert_eq!(one(&mut s, "CASE WHEN @d > 45349.9 THEN 1 ELSE 0 END, CASE WHEN CAST('19000101' AS datetime) = 0 THEN 1 ELSE 0 END"), "0|1");
    for e in ["@d + @b", "NULLIF(@d, @b)", "@s + @m", "@s + @s", "GREATEST(@d, @b)"] {
        assert_eq!(error(&mut s, &format!("{declare} SELECT {e}")), 8115, "{e}");
    }
}

#[test]
fn small_numbers() {
    let mut s = session();
    let declare = "DECLARE @t tinyint = 7, @i smallint = 7, @b varbinary(8) = 0x0107, @k bit = 1, @z bit = 0, @m smallmoney = 1.25, @g bigint = 5000000000;";
    assert_eq!(rows(&mut s, &format!("{declare} SELECT CASE WHEN @t = @b THEN 1 ELSE 0 END, CASE WHEN @i IN (0x010007) THEN 1 ELSE 0 END, @t + @b")), ["0|0|14"]);
    assert_eq!(rows(&mut s, &format!("{declare} SELECT @k * 1.5, @z * 0.5")), ["1.50|0.00"]);
    for e in ["@k * 0.5", "@t - CAST(9 AS tinyint)", "@i * CAST(32767 AS smallint)", "@m % @g"] {
        assert_eq!(error(&mut s, &format!("{declare} SELECT {e}")), 8115, "{e}");
    }
}

#[test]
fn concat_reads_bytes_as_the_result_type() {
    let mut s = session();
    assert_eq!(rows(&mut s, "SELECT CONCAT(N'x', 0x41004200), CONCAT('x', 0x4142)"), ["xAB|xAB"]);
}

#[test]
fn a_recursive_member_repeats_the_types_of_the_anchor() {
    let mut s = session();
    let run = |s: &mut Session, anchor: &str, member: &str| s.execute_batch(&format!(
        "WITH r AS (SELECT {anchor} AS n, 1 AS k UNION ALL SELECT {member}, k + 1 FROM r WHERE k < 3) SELECT * FROM r")).err().map(|e| (e.number, e.message));
    for (anchor, member) in [("1", "n + 1"), ("1", "NULL"), ("'a'", "n"), ("CAST('a' AS varchar(max))", "n + 'b'"), ("1.5", "2.5"),
        ("GETDATE()", "n + 1"), ("CAST(1 AS real)", "CAST(2 AS float(24))"), ("N'a' COLLATE Latin1_General_BIN", "n")] {
        assert_eq!(run(&mut s, anchor, member), None, "{anchor}, {member}");
    }
    for (anchor, member) in [("NULL", "'a'"), ("'a'", "'bb'"), ("CAST('a' AS varchar(9))", "n + 'b'"), ("CAST(1 AS bigint)", "k"), ("1.5", "2.55"),
        ("CAST(1 AS decimal(9,2))", "CAST(1 AS numeric(9,2))"), ("'a' COLLATE Latin1_General_BIN", "'b'"), ("1", "CAST(1 AS sql_variant)")] {
        assert_eq!(run(&mut s, anchor, member), Some((240,
            "Types don't match between the anchor and the recursive part in column \"n\" of recursive query \"r\".".to_owned())), "{anchor}, {member}");
    }
}

#[test]
fn type_functions_find_user_types() {
    let mut s = session();
    s.execute_batch("CREATE TYPE dbo.code FROM nvarchar(20) NOT NULL").unwrap();
    s.execute_batch("CREATE TYPE dbo.list AS TABLE (a int)").unwrap();
    assert_eq!(rows(&mut s, "SELECT TYPE_NAME(TYPE_ID('dbo.code')), TYPE_NAME(TYPE_ID('[LIST]')), TYPE_ID('dbo.int'), TYPE_ID('sys.int'), TYPE_NAME(98)"),
        ["code|list|NULL|56|sql_variant"]);
    assert_eq!(rows(&mut s, "SELECT TYPEPROPERTY('code', 'Precision'), TYPEPROPERTY('dbo.code', 'AllowsNull'), TYPEPROPERTY('decimal', 'Scale'), TYPEPROPERTY('varchar', 'Scale')"),
        ["20|0|38|NULL"]);
}
