//! The column types of joined queries, measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlType};

#[test]
fn a_join_keeps_the_types_of_computed_columns() {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    for sql in ["CREATE TABLE dbo.m(id int NOT NULL PRIMARY KEY)",
        "CREATE TABLE dbo.x(id int NOT NULL PRIMARY KEY, mid int, i int, b bigint, v varchar(10), n nvarchar(10))",
        "INSERT dbo.m VALUES (1), (2)", "INSERT dbo.x VALUES (1, 1, NULL, 5000000000, 'ab', N'cd')"]
    {
        s.execute_batch(sql).unwrap();
    }
    for (e, ty, nullable) in [
        ("COALESCE(x.i, x.b)", SqlType::BigInt, true),
        ("IIF(x.id = 1, x.b, x.i)", SqlType::BigInt, true),
        ("COALESCE(x.v, x.n)", SqlType::NVarChar(Some(10)), true),
        ("UPPER(x.v)", SqlType::VarChar(Some(10)), true),
        ("NULLIF(x.i, 1)", SqlType::Int, true),
        ("ISNULL(x.i, 0)", SqlType::Int, false),
        ("'abc'", SqlType::VarChar(Some(3)), false),
        ("CASE WHEN x.i = 1 THEN 'a' ELSE 'bcd' END", SqlType::VarChar(Some(3)), false),
    ] {
        for join in ["JOIN", "LEFT JOIN"] {
            let sql = format!("SELECT m.id, {e} AS r FROM dbo.m m {join} dbo.x x ON x.mid = m.id ORDER BY m.id");
            let out = s.execute_batch(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!("{sql}") };
            assert_eq!((&set.columns[1].sql_type, set.columns[1].nullable), (&ty, nullable), "{sql}");
        }
    }
    let out = s.execute_batch("SELECT COALESCE(x.i, x.b) FROM dbo.m m JOIN dbo.x x ON x.mid = m.id").unwrap();
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!() };
    assert_eq!(set.rows[0][0].as_i64().unwrap(), Some(5_000_000_000));
}
