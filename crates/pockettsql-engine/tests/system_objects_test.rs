//! System objects in the catalog, spt_values and windows without an order, as
//! measured on SQL Server 2022.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

fn text(s: &mut Session, sql: &str) -> String {
    let out = s.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    out.into_iter().flat_map(|o| match o {
        ExecOutput::ResultSet(r) => r.rows,
        ExecOutput::Error(e) => panic!("{sql}: {e:?}"),
        _ => Vec::new(),
    }).map(|row| row.iter().map(|v| if v.is_null() { "NULL".into() } else { v.to_display_string() }).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>().join(";")
}

#[test]
fn system_objects_have_ids_and_columns() {
    let mut s = session();
    assert_eq!(text(&mut s, "SELECT OBJECT_ID('sys.objects'), OBJECT_ID('SYS.sp_help'), OBJECT_ID('sp_help'), OBJECT_ID('sysobjects'),
        OBJECT_ID('INFORMATION_SCHEMA.TABLES'), OBJECT_ID('objects'), OBJECT_ID('sys.nosuch'), OBJECT_ID('sys.objects', 'U')"),
        "-385 -784136858 -784136858 -105 -157756449 NULL NULL NULL");
    assert_eq!(text(&mut s, "SELECT OBJECT_NAME(-385), OBJECT_SCHEMA_NAME(-157756449), COL_NAME(-385, 1), COL_LENGTH('sysobjects', 'name'),
        OBJECTPROPERTY(-385, 'IsView'), OBJECTPROPERTY(-385, 'IsMSShipped')"), "objects INFORMATION_SCHEMA name 256 1 1");
    s.execute_batch("CREATE TABLE dbo.t (a int)").unwrap();
    assert_eq!(text(&mut s, "SELECT o.name, c.name FROM sys.all_objects o JOIN sys.all_columns c ON c.object_id = o.object_id
        WHERE o.name IN ('t', 'schemas') ORDER BY o.name, c.column_id"), "schemas name;schemas schema_id;schemas principal_id;t a");
    assert_eq!(text(&mut s, "SELECT name FROM sys.objects WHERE is_ms_shipped = 0"), "t");
    assert_eq!(text(&mut s, "SELECT COUNT(*) FROM sys.objects WHERE is_ms_shipped = 1"), "110");
    for name in ["objects", "tables", "columns", "database_principals"] {
        assert_eq!(s.execute_batch(&format!("SELECT * FROM {name}")).unwrap_err().number, 208, "{name}");
    }
}

#[test]
fn system_views_generate_rows() {
    let mut s = session();
    for source in ["sys.all_objects a CROSS JOIN sys.all_objects b", "sys.all_columns a CROSS JOIN sys.all_columns b",
        "sys.columns a CROSS JOIN sys.columns b", "sys.objects a CROSS JOIN sys.objects b"] {
        assert_eq!(text(&mut s, &format!("WITH n AS (SELECT TOP (1000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS i FROM {source})
            SELECT COUNT(*), SUM(i) FROM n")), "1000 500500", "{source}");
    }
    assert_eq!(text(&mut s, "SELECT COUNT(*), MIN(number), MAX(number) FROM master..spt_values WHERE type = 'P'"), "2048 0 2047");
    assert_eq!(text(&mut s, "USE tempdb; SELECT COUNT(*) FROM master.dbo.spt_values"), "2574");
    assert_eq!(s.execute_batch("SELECT 1 FROM spt_values").unwrap_err().number, 208);
}

#[test]
fn numbers_of_many_rows_stop_early() {
    let mut s = session();
    assert_eq!(text(&mut s, "WITH a AS (SELECT 1 x UNION ALL SELECT 1), b AS (SELECT 1 x FROM a p, a q), c AS (SELECT 1 x FROM b p, b q),
        d AS (SELECT 1 x FROM c p, c q), e AS (SELECT 1 x FROM d p, d q), n AS (SELECT ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) i FROM e p, e q)
        SELECT TOP (4) i FROM n ORDER BY i"), "1;2;3;4");
}

#[test]
fn a_window_without_an_order_reads_an_index() {
    let mut s = session();
    s.execute_batch("CREATE TABLE h (k int PRIMARY KEY, g int, v varchar(9), w int); INSERT h VALUES (9,1,'a',1), (4,2,'b',1), (7,1,'c',1), (1,2,'d',1);
        CREATE INDEX ix ON h (v DESC)").unwrap();
    let none = "OVER (ORDER BY (SELECT NULL))";
    assert_eq!(text(&mut s, &format!("SELECT k, ROW_NUMBER() {none} FROM h")), "1 1;7 2;4 3;9 4");
    assert_eq!(text(&mut s, &format!("SELECT k, w, ROW_NUMBER() {none} FROM h")), "1 1 1;4 1 2;7 1 3;9 1 4");
    assert_eq!(text(&mut s, &format!("SELECT k, LAG(k) {none}, LAST_VALUE(k) {none}, SUM(k) {none}, RANK() {none} FROM h ORDER BY k")),
        "1 NULL 9 21 1;4 7 9 21 1;7 1 9 21 1;9 4 9 21 1");
    assert_eq!(text(&mut s, "SELECT TOP 2 k, n FROM (SELECT k, ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) n FROM h) x ORDER BY n DESC"), "9 4;4 3");
    assert_eq!(text(&mut s, "SELECT -n AS n, k FROM (SELECT k, ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) n FROM h) x ORDER BY n"), "-4 9;-3 4;-2 7;-1 1");
}

#[test]
fn sys_columns_vector_metadata_is_gated_by_sql2025() {
    let mut s22 = session();
    s22.execute_batch("CREATE TABLE dbo.t22 (id INT NOT NULL)").unwrap();
    let cols22 = s22.execute_batch("SELECT TOP 0 * FROM sys.columns").unwrap();
    let col_count_22 = cols22.into_iter().find_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r.columns.len()),
        _ => None,
    }).unwrap();
    assert_eq!(col_count_22, 40);
    assert_eq!(
        s22.execute_batch("SELECT vector_dimensions FROM sys.columns").unwrap_err().number,
        207
    );

    let inst25 = Instance::in_memory().unwrap();
    inst25.set_sql_version(pockettsql_types::version::SqlServerVersion::Sql2025);
    let mut s25 = Engine::new(inst25).open_session("master", "sa").unwrap();
    s25.execute_batch("CREATE TABLE dbo.t25 (id INT NOT NULL, emb VECTOR(3) NULL)").unwrap();
    let cols25 = s25.execute_batch("SELECT TOP 0 * FROM sys.columns").unwrap();
    let col_count_25 = cols25.into_iter().find_map(|o| match o {
        ExecOutput::ResultSet(r) => Some(r.columns.len()),
        _ => None,
    }).unwrap();
    assert_eq!(col_count_25, 43);
    assert_eq!(
        text(&mut s25, "SELECT name, vector_dimensions, vector_base_type, vector_base_type_desc FROM sys.columns WHERE object_id = OBJECT_ID('dbo.t25') ORDER BY column_id"),
        "id NULL NULL NULL;emb 3 0 float32"
    );
    assert_eq!(
        text(&mut s25, "SELECT COUNT(*) FROM sys.all_columns WHERE vector_dimensions IS NOT NULL"),
        "1"
    );
}
