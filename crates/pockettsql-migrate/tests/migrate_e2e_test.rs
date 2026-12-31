use std::fs::File;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use chrono::{NaiveDate, NaiveTime};
use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_migrate::{
    BacpacMigrateOptions, LiveMigrateOptions, migrate_bacpac, migrate_live,
};
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_options};
use pockettsql_tds::{TdsClient, TdsClientConfig, TdsEncryptMode};
use pockettsql_types::ExecOutput;
use uuid::Uuid;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Values of the common types, with the edges where two spellings are possible.
const KINDS_COLUMNS: &str = "Id INT PRIMARY KEY, Big BIGINT, Flag BIT, Tiny TINYINT, Price DECIMAL(10,2), Cash MONEY, Ratio FLOAT, Single REAL, Code CHAR(5), Label VARCHAR(20), Note NVARCHAR(MAX), Raw VARBINARY(8), Tag UNIQUEIDENTIFIER, Day DATE, Moment DATETIME2(3)";
const KINDS_ROWS: &str = "(1, 9007199254740993, 1, 255, 12.50, 1234.5678, 0.1, 0.1, 'ab', 'plain', N'\u{10d0} text', 0x0100, '6F9619FF-8B86-D011-B42D-00C04FC964FF', '2026-02-28', '2026-02-28 10:11:12.120'),
               (2, -1, 0, 0, -0.10, -0.0001, -1e300, 0, '', '', N'', 0x, NULL, '0001-01-01', '9999-12-31 23:59:59.999'),
               (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)";

async fn seed_live_source_server(port: u16) {
    let mut cfg = TdsClientConfig::parse(&format!(
        "Server=127.0.0.1,{port};User Id=sa;Password=;Encrypt=Disable"
    ))
    .unwrap();
    cfg.encrypt = TdsEncryptMode::Disable;
    let mut client = TdsClient::connect(cfg).await.unwrap();

    client.query("CREATE DATABASE ShopDb;").await.unwrap();
    client.query("USE ShopDb;").await.unwrap();
    client.query("CREATE SCHEMA sales;").await.unwrap();
    client
        .query("CREATE TYPE dbo.IdListType AS TABLE (Id INT NOT NULL);")
        .await
        .unwrap();
    client
        .query("CREATE SEQUENCE sales.SeqOrder AS BIGINT START WITH 500 INCREMENT BY 10;")
        .await
        .unwrap();
    client
        .query("CREATE TABLE sales.AuditLog (Msg NVARCHAR(100) NOT NULL);")
        .await
        .unwrap();
    client
        .query(
            "CREATE TABLE sales.Customers (
                Id INT IDENTITY(100, 5) NOT NULL CONSTRAINT PK_Customers PRIMARY KEY,
                Code NVARCHAR(20) NOT NULL CONSTRAINT UQ_Customers_Code UNIQUE,
                Name NVARCHAR(100) NOT NULL CONSTRAINT DF_Customers_Name DEFAULT N'Anon',
                IsActive BIT NOT NULL CONSTRAINT DF_Customers_Active DEFAULT 1,
                CONSTRAINT CK_Customers_IdPos CHECK (Id > 0)
            );",
        )
        .await
        .unwrap();
    client
        .query(
            "SET IDENTITY_INSERT sales.Customers ON;
             INSERT INTO sales.Customers (Id, Code, Name, IsActive) VALUES
               (100, N'C100', N'Alice', 1),
               (105, N'C105', N'İstanbul Corp', 1);
             SET IDENTITY_INSERT sales.Customers OFF;",
        )
        .await
        .unwrap();
    client
        .query(
            "CREATE TABLE sales.Orders (
                OrderId INT NOT NULL CONSTRAINT PK_Orders PRIMARY KEY,
                CustomerId INT NOT NULL,
                Amt MONEY NOT NULL,
                Tax DECIMAL(12, 4) NULL,
                Ratio FLOAT NULL,
                Tag CHAR(5) NOT NULL,
                Note NVARCHAR(MAX) NULL,
                Payload VARBINARY(MAX) NULL,
                RowGuid UNIQUEIDENTIFIER NOT NULL,
                OrderDate DATE NULL,
                OrderTime TIME(3) NULL,
                CreatedAt DATETIME2(7) NULL,
                CreatedOffset DATETIMEOFFSET(7) NULL,
                MetaXml XML NULL,
                DoubleAmt AS (Amt * 2),
                CONSTRAINT FK_Orders_Customer FOREIGN KEY (CustomerId) REFERENCES sales.Customers(Id)
            );",
        )
        .await
        .unwrap();
    client
        .query(
            "CREATE INDEX IX_Orders_Customer ON sales.Orders (CustomerId ASC) INCLUDE (Amt, Note);",
        )
        .await
        .unwrap();
    client
        .query(
            "INSERT INTO sales.Orders (OrderId, CustomerId, Amt, Tax, Ratio, Tag, Note, Payload, RowGuid, OrderDate, OrderTime, CreatedAt, CreatedOffset, MetaXml) VALUES
               (1, 100, 125.5000, 12.3456, 0.25, 'ORD01', N'First order İstanbul', 0xCAFEBABE, '11111111-2222-3333-4444-555555555555', '2026-12-13', '14:05:09.123', '2026-12-13 14:05:09.1234567', '2026-12-13 14:05:09.1234567 +03:00', '<o id=\"1\"/>'),
               (2, 105, 50.0000, NULL, NULL, 'ORD02', NULL, 0x, 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee', NULL, NULL, NULL, NULL, NULL);",
        )
        .await
        .unwrap();
    client
        .query("CREATE SYNONYM dbo.OrderSyn FOR sales.Orders;")
        .await
        .unwrap();
    client
        .query(
            "CREATE VIEW sales.vw_OrdersSummary AS
             SELECT o.OrderId, c.Name AS CustomerName, o.Amt, o.DoubleAmt
             FROM sales.Orders o
             JOIN sales.Customers c ON c.Id = o.CustomerId;",
        )
        .await
        .unwrap();
    client
        .query(
            "CREATE FUNCTION dbo.fn_DoubleInt(@x INT) RETURNS INT AS
             BEGIN
                 RETURN @x * 2;
             END;",
        )
        .await
        .unwrap();
    client
        .query(
            "CREATE PROCEDURE sales.usp_GetOrderByCust @CustId INT AS
             BEGIN
                 SELECT OrderId, Amt FROM sales.Orders WHERE CustomerId = @CustId;
             END;",
        )
        .await
        .unwrap();
    client
        .query(
            "CREATE TRIGGER sales.tr_Customers_Ins ON sales.Customers AFTER INSERT AS
             BEGIN
                 INSERT INTO sales.AuditLog (Msg) SELECT Name FROM inserted;
             END;",
        )
        .await
        .unwrap();

    client.query("CREATE DATABASE HrDb;").await.unwrap();
    client.query("USE HrDb;").await.unwrap();
    client.query("CREATE TABLE dbo.Events (Id INT PRIMARY KEY, Kind INT);").await.unwrap();
    client.query("CREATE UNIQUE INDEX IX_Early ON dbo.Events(Kind) WHERE Id < 7;").await.unwrap();
    client.query("CREATE TABLE dbo.Samples (Kind INT, Note NVARCHAR(8));").await.unwrap();
    for start in (0..2003).step_by(250) {
        let ids = start..(start + 250).min(2003);
        let events = ids.clone().map(|i| format!("({i},{})", i%7)).collect::<Vec<_>>().join(",");
        let samples = ids.map(|i| format!("({},{})", i%7, if i%3 == 0 {"NULL"} else {"N'NULL'"}))
            .collect::<Vec<_>>().join(",");
        client.query(&format!("INSERT INTO dbo.Events VALUES {events};")).await.unwrap();
        client.query(&format!("INSERT INTO dbo.Samples VALUES {samples};")).await.unwrap();
    }
    client
        .query("CREATE TABLE dbo.Stamps (Id INT PRIMARY KEY, At DATETIME NOT NULL, Minute SMALLDATETIME NULL,
               Clock TIME(0) NULL, Fine TIME(7) NULL);")
        .await
        .unwrap();
    client
        .query(
            "INSERT INTO dbo.Stamps VALUES (1, '2026-06-02 09:23:10.903', '2026-06-02 09:23:00', '08:00:00', '23:59:59.9999999'),
               (2, '2026-12-31 23:59:59.997', NULL, NULL, NULL),
               (3, '1753-01-01 00:00:00.007', '1900-01-01 00:00:00', '00:00:00', '14:05:09.1230000');",
        )
        .await
        .unwrap();
    client.query("CREATE TABLE dbo.Zones (Id INT PRIMARY KEY, Zoned DATETIMEOFFSET(2));").await.unwrap();
    client.query("INSERT INTO dbo.Zones VALUES (1, '2026-02-28 10:11:12.10 +05:00'), (2, '2026-02-28 00:00:00 -11:30');").await.unwrap();
    client.query(&format!("CREATE TABLE dbo.Kinds ({KINDS_COLUMNS});")).await.unwrap();
    client.query(&format!("INSERT INTO dbo.Kinds VALUES {KINDS_ROWS};")).await.unwrap();
    client
        .query("CREATE TABLE dbo.Employees (EmpId INT PRIMARY KEY, FullName NVARCHAR(80) NOT NULL);")
        .await
        .unwrap();
    client
        .query("INSERT INTO dbo.Employees VALUES (1, N'Ada Lovelace'), (2, N'Grace Hopper');")
        .await
        .unwrap();
}

fn verify_migrated_shop_db(data_dir: &std::path::Path) {
    let inst = Instance::open_dir(data_dir).unwrap();
    let engine = Engine::new(inst.clone());

    let mut sess = engine.open_session("ShopDb", "sa").unwrap();
    // 1. Check view & joined rows
    let v_out = sess
        .execute_batch("SELECT OrderId, CustomerName FROM sales.vw_OrdersSummary ORDER BY OrderId;")
        .unwrap();
    let ExecOutput::ResultSet(rs) = &v_out[0] else {
        panic!("expected view result set");
    };
    assert_eq!(rs.rows.len(), 2);
    assert_eq!(rs.rows[0][1].to_display_string(), "Alice");
    assert_eq!(rs.rows[1][1].to_display_string(), "İstanbul Corp");

    // 2. Check scalar function & procedure
    let f_out = sess.execute_batch("SELECT dbo.fn_DoubleInt(21);").unwrap();
    let ExecOutput::ResultSet(frs) = &f_out[0] else {
        panic!("expected function result set");
    };
    assert_eq!(frs.rows[0][0].as_i64().unwrap(), Some(42));

    let p_out = sess.execute_batch("EXEC sales.usp_GetOrderByCust @CustId = 105;").unwrap();
    let prs = p_out
        .iter()
        .find_map(|o| if let ExecOutput::ResultSet(r) = o { Some(r) } else { None })
        .expect("expected SP result set");
    assert_eq!(prs.rows.len(), 1);
    assert_eq!(prs.rows[0][0].as_i64().unwrap(), Some(2));

    // 3. Identity continuation (100, 105 -> next INSERT must be 110) + trigger execution
    let id_out = sess
        .execute_batch(
            "INSERT INTO sales.Customers (Code, Name) VALUES (N'C110', N'Bob'); SELECT CAST(SCOPE_IDENTITY() AS INT);",
        )
        .unwrap();
    let irs = id_out
        .iter()
        .find_map(|o| if let ExecOutput::ResultSet(r) = o { Some(r) } else { None })
        .expect("expected identity result set");
    assert_eq!(irs.rows[0][0].as_i64().unwrap(), Some(110));

    let trig_out = sess
        .execute_batch("SELECT Msg FROM sales.AuditLog ORDER BY Msg;")
        .unwrap();
    let ExecOutput::ResultSet(trs) = &trig_out[0] else {
        panic!("expected audit log result set");
    };
    assert!(
        trs.rows.iter().any(|r| r[0].to_display_string() == "Bob"),
        "expected trigger to log 'Bob'"
    );

    // 4. Optimizer __sys_table_stats populated during finalize
    let db_conn = rusqlite::Connection::open(inst.parallel_read_db_path("ShopDb").unwrap()).unwrap();
    let stat_cnt: i64 = db_conn
        .query_row("SELECT COUNT(*) FROM __sys_table_stats;", [], |r| r.get(0))
        .unwrap();
    assert!(stat_cnt >= 2, "expected __sys_table_stats populated, got {stat_cnt}");

    // 5. Second database HrDb exists cleanly
    let mut hr_sess = engine.open_session("HrDb", "sa").unwrap();

    // The loaded rows match the ones that an INSERT stores, value by value.
    let out = hr_sess
        .execute_batch(
            "CREATE TABLE #Expected (Id INT, At DATETIME, Minute SMALLDATETIME, Clock TIME(0), Fine TIME(7));
             INSERT INTO #Expected VALUES (1, '2026-06-02 09:23:10.903', '2026-06-02 09:23:00', '08:00:00', '23:59:59.9999999'),
               (2, '2026-12-31 23:59:59.997', NULL, NULL, NULL),
               (3, '1753-01-01 00:00:00.007', '1900-01-01 00:00:00', '00:00:00', '14:05:09.1230000');
             SELECT Id, At, Minute, Clock, Fine FROM dbo.Stamps EXCEPT SELECT Id, At, Minute, Clock, Fine FROM #Expected;
             SELECT Id FROM dbo.Stamps WHERE Clock = '08:00:00' OR Fine = '14:05:09.123' ORDER BY Id;",
        )
        .unwrap();
    let sets: Vec<_> = out.iter().filter_map(|o| if let ExecOutput::ResultSet(rs) = o { Some(&rs.rows) } else { None }).collect();
    assert!(sets[0].is_empty(), "changed on the way: {:?}", sets[0]);
    assert_eq!(sets[1].len(), 2);
    let out = hr_sess
        .execute_batch(&format!(
            "CREATE TABLE dbo.ExpectedZones (Id INT PRIMARY KEY, Zoned DATETIMEOFFSET(2));
             INSERT INTO dbo.ExpectedZones VALUES (1, '2026-02-28 10:11:12.10 +05:00'), (2, '2026-02-28 00:00:00 -11:30');
             CREATE TABLE dbo.ExpectedKinds ({KINDS_COLUMNS}); INSERT INTO dbo.ExpectedKinds VALUES {KINDS_ROWS};
             SELECT * FROM dbo.Kinds EXCEPT SELECT * FROM dbo.ExpectedKinds;"
        ))
        .unwrap();
    let changed = out.iter().find_map(|o| if let ExecOutput::ResultSet(r) = o { Some(r) } else { None })
        .expect("expected the changed rows");
    assert!(changed.rows.is_empty(), "changed on the way: {:?}", changed.rows);
    // SQLite compares the stored form, which an index on the column uses too.
    let stored = rusqlite::Connection::open_with_flags(
        inst.parallel_read_db_path("HrDb").unwrap(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let dump = |table: &str| -> Vec<String> {
        let mut read = stored.prepare(&format!("SELECT * FROM {table} ORDER BY 1")).unwrap();
        let width = read.column_count();
        read.query_map([], |row| (0..width).map(|i| Ok(format!("{:?}", row.get_ref(i)?))).collect::<Result<Vec<_>, _>>())
            .unwrap().map(|row| row.unwrap().join(" | ")).collect()
    };
    assert_eq!(dump("dbo__Kinds"), dump("dbo__ExpectedKinds"));
    assert_eq!(dump("dbo__Zones"), dump("dbo__ExpectedZones"));
    hr_sess.execute_batch("INSERT INTO dbo.Events VALUES (2100, 0);").unwrap();
    let duplicate = hr_sess.execute_batch("INSERT INTO dbo.Events VALUES (-1, 0);").unwrap_err();
    assert!(matches!(duplicate.number, 2601 | 2627), "{duplicate}");
    let hr_out = hr_sess
        .execute_batch("SELECT FullName FROM dbo.Employees ORDER BY EmpId;")
        .unwrap();
    let ExecOutput::ResultSet(hrs) = &hr_out[0] else {
        panic!("expected HrDb result set");
    };
    assert_eq!(hrs.rows.len(), 2);
    assert_eq!(hrs.rows[0][0].to_display_string(), "Ada Lovelace");
}

#[tokio::test]
async fn live_tds_migration_all_encrypt_modes_and_features() {
    let src_dir = TempDirGuard::new("pockettsql_mig_src");
    let (bound, _health, srv_handle) = start_server_with_options(ServerOptions {
        addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        storage: ServerStorage::Directory(src_dir.path().to_path_buf()),
        ..Default::default()
    })
    .await
    .unwrap();

    seed_live_source_server(bound.port()).await;

    // 1. Dry run (Plaintext)
    let dry_dir = TempDirGuard::new("pockettsql_mig_dry");
    let dry_rep = migrate_live(&LiveMigrateOptions {
        source: format!(
            "Server=127.0.0.1,{};User Id=sa;Password=;Encrypt=Disable",
            bound.port()
        ),
        databases: Vec::new(),
        all_user_dbs: true,
        data_dir: dry_dir.path().to_path_buf(),
        replace: true,
        dry_run: true,
        verify: false,
        encrypt: None,
        trust_server_certificate: None,
        batch_size: 1000,
        strict_modules: false,
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(dry_rep.dry_run);
    assert_eq!(dry_rep.databases.len(), 2);
    assert!(dry_rep.databases.iter().all(|d| d.tables.iter().all(|t| t.rows_loaded == 0)));

    // 2. Full live migration across Disable, Require (TLS), and Strict (TDS 8.0)
    for (idx, enc_str, trust) in [
        ("disable", "Disable", false),
        ("require", "Require", true),
        ("strict", "Strict", true),
    ] {
        let out_dir = TempDirGuard::new(&format!("pockettsql_mig_{idx}"));
        let trust_part = if trust { ";TrustServerCertificate=True" } else { "" };
        let report = migrate_live(&LiveMigrateOptions {
            source: format!(
                "Server=127.0.0.1,{};User Id=sa;Password=;Encrypt={enc_str}{trust_part}",
                bound.port()
            ),
            databases: Vec::new(),
            all_user_dbs: true,
            data_dir: out_dir.path().to_path_buf(),
            replace: true,
            dry_run: false,
            verify: true,
            encrypt: None,
            trust_server_certificate: None,
            batch_size: 250,
            strict_modules: false,
            ..Default::default()
        })
        .await
        .unwrap();

        assert_eq!(report.mode, "live");
        assert!(!report.dry_run);
        assert_eq!(report.databases.len(), 2, "mode={enc_str}");
        for db in &report.databases {
            assert!(
                db.warnings.is_empty(),
                "unexpected warnings in {} ({enc_str}): {:?}",
                db.database,
                db.warnings
            );
            for tbl in &db.tables {
                if matches!(tbl.name.as_str(), "Events" | "Samples") {
                    assert_eq!(tbl.rows_loaded, 2003);
                }
                let ver = tbl.verification.as_ref().unwrap();
                assert!(
                    ver.rows_matched,
                    "verify mismatch in {}.{} ({enc_str}): {:?}",
                    tbl.schema,
                    tbl.name,
                    ver.sample_mismatch
                );
            }
        }
        verify_migrated_shop_db(out_dir.path());
    }

    srv_handle.abort();
}

fn push_utf16_2byte(buf: &mut Vec<u8>, s: Option<&str>) {
    match s {
        None => buf.extend_from_slice(&0xFFFF_u16.to_le_bytes()),
        Some(text) => {
            let u16s: Vec<u16> = text.encode_utf16().collect();
            buf.extend_from_slice(&((u16s.len() * 2) as u16).to_le_bytes());
            for u in u16s {
                buf.extend_from_slice(&u.to_le_bytes());
            }
        }
    }
}

fn push_utf16_fixed_nonnull(buf: &mut Vec<u8>, text: &str, char_len: usize) {
    let mut u16s: Vec<u16> = text.encode_utf16().collect();
    u16s.resize(char_len, ' ' as u16);
    for u in u16s.into_iter().take(char_len) {
        buf.extend_from_slice(&u.to_le_bytes());
    }
}

fn push_utf16_plp(buf: &mut Vec<u8>, s: Option<&str>) {
    match s {
        None => buf.extend_from_slice(&u64::MAX.to_le_bytes()),
        Some(text) => {
            let mut bytes = Vec::with_capacity(text.len() * 2);
            for u in text.encode_utf16() {
                bytes.extend_from_slice(&u.to_le_bytes());
            }
            buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            buf.extend_from_slice(&bytes);
        }
    }
}

fn push_binary_plp(buf: &mut Vec<u8>, data: Option<&[u8]>) {
    match data {
        None => buf.extend_from_slice(&u64::MAX.to_le_bytes()),
        Some(bytes) => {
            buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            buf.extend_from_slice(bytes);
        }
    }
}

fn push_guid_1byte(buf: &mut Vec<u8>, g: Option<Uuid>) {
    match g {
        None => buf.push(0xFF),
        Some(u) => {
            buf.push(16);
            buf.extend_from_slice(&u.to_bytes_le());
        }
    }
}

fn push_decimal_1byte(buf: &mut Vec<u8>, prec: u8, scale: u8, sign: u8, mag: u128) {
    buf.push(19);
    buf.push(prec);
    buf.push(scale);
    buf.push(sign);
    buf.extend_from_slice(&mag.to_le_bytes());
}

fn days_from_0001_01_01(d: NaiveDate) -> u32 {
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
    (d - epoch).num_days() as u32
}

fn ticks_100ns(t: NaiveTime) -> u64 {
    use chrono::Timelike;
    let secs = t.num_seconds_from_midnight() as u64;
    let nanos = t.nanosecond() as u64;
    secs * 10_000_000 + nanos / 100
}

struct BacpacItemRow<'a> {
    id: i32,
    parent_id: i32,
    flag_nn: bool,
    flag_null: Option<bool>,
    amt_decimal_10_2: u128,
    tag_char4_nn: &'a str,
    name_vc: &'a str,
    body_nvmax: Option<&'a str>,
    blob_vbmax: Option<&'a [u8]>,
    row_guid: Uuid,
    d: NaiveDate,
    t: NaiveTime,
    xml_doc: Option<&'a str>,
}

fn build_bacpac_item_row(row: &BacpacItemRow<'_>) -> Vec<u8> {
    let mut r = Vec::new();
    // ItemId: INT NOT NULL -> 0B prefix, 4B LE
    r.extend_from_slice(&row.id.to_le_bytes());
    // ParentId: INT NOT NULL -> 0B prefix, 4B LE
    r.extend_from_slice(&row.parent_id.to_le_bytes());
    // FlagNN: BIT NOT NULL -> ALWAYS 1B length prefix in DacFx
    r.push(1);
    r.push(u8::from(row.flag_nn));
    // FlagNull: BIT NULL -> 1B length prefix
    match row.flag_null {
        None => r.push(0xFF),
        Some(b) => {
            r.push(1);
            r.push(u8::from(b));
        }
    }
    // Price: DECIMAL(10, 2) NOT NULL -> ALWAYS 1B length prefix (19B)
    push_decimal_1byte(&mut r, 10, 2, 1, row.amt_decimal_10_2);
    // TagNN: CHAR(4) NOT NULL -> 0B prefix, 8 bytes UTF-16LE
    push_utf16_fixed_nonnull(&mut r, row.tag_char4_nn, 4);
    // Name: VARCHAR(40) NOT NULL -> 2B LE prefix UTF-16LE
    push_utf16_2byte(&mut r, Some(row.name_vc));
    // Body: NVARCHAR(MAX) NULL -> 8B LE PLP UTF-16LE
    push_utf16_plp(&mut r, row.body_nvmax);
    // Blob: VARBINARY(MAX) NULL -> 8B LE PLP
    push_binary_plp(&mut r, row.blob_vbmax);
    // RowGuid: UNIQUEIDENTIFIER NOT NULL -> ALWAYS 1B length prefix
    push_guid_1byte(&mut r, Some(row.row_guid));
    // ItemDate: DATE NULL -> 1B prefix + 3B days
    r.push(3);
    r.extend_from_slice(&days_from_0001_01_01(row.d).to_le_bytes()[..3]);
    // ItemTime: TIME(3) NOT NULL -> 0B prefix, 5B 100ns ticks
    r.extend_from_slice(&ticks_100ns(row.t).to_le_bytes()[..5]);
    // ItemXml: XML NULL -> 8B LE PLP UTF-16LE
    push_utf16_plp(&mut r, row.xml_doc);
    r
}

#[test]
fn bacpac_offline_import_e2e_types_multi_bcp_and_warnings() {
    let tmp = TempDirGuard::new("pockettsql_bacpac_e2e");
    let bacpac_path = tmp.path().join("sample.bacpac");

    let model_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<DataSchemaModel FileFormatVersion="1.2" SchemaVersion="2.9" DspName="Microsoft.Data.Tools.Schema.Sql.Sql170DatabaseSchemaProvider" CollationLcid="1033" CollationCaseSensitive="False" xmlns="http://schemas.microsoft.com/sqlserver/dac/Serialization/2012/02">
  <Model>
    <Element Type="SqlAssembly" Name="[CustomClr]">
      <Property Name="PermissionSet" Value="1" />
    </Element>
    <Element Type="SqlSchema" Name="[sales]" />
    <Element Type="SqlSequence" Name="[sales].[SeqNum]">
      <Property Name="StartValue" Value="10" />
      <Property Name="Increment" Value="5" />
      <Relationship Name="TypeSpecifier">
        <Entry>
          <Element Type="SqlTypeSpecifier">
            <Relationship Name="Type">
              <Entry><References ExternalSource="BuiltIns" Name="[bigint]" /></Entry>
            </Relationship>
          </Element>
        </Entry>
      </Relationship>
    </Element>
    <Element Type="SqlTableType" Name="[dbo].[IntSet]">
      <Relationship Name="Columns">
        <Entry>
          <Element Type="SqlTableTypeSimpleColumn" Name="[dbo].[IntSet].[Id]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier">
              <Entry><Element Type="SqlTypeSpecifier"><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[int]" /></Entry></Relationship></Element></Entry>
            </Relationship>
          </Element>
        </Entry>
      </Relationship>
    </Element>
    <Element Type="SqlTable" Name="[dbo].[Parent]">
      <Relationship Name="Columns">
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[dbo].[Parent].[Id]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier">
              <Entry><Element Type="SqlTypeSpecifier"><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[int]" /></Entry></Relationship></Element></Entry>
            </Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[dbo].[Parent].[Code]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier">
              <Entry><Element Type="SqlTypeSpecifier"><Property Name="Length" Value="20" /><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[nvarchar]" /></Entry></Relationship></Element></Entry>
            </Relationship>
          </Element>
        </Entry>
      </Relationship>
    </Element>
    <Element Type="SqlPrimaryKeyConstraint" Name="[dbo].[PK_Parent]">
      <Relationship Name="DefiningTable"><Entry><References Name="[dbo].[Parent]" /></Entry></Relationship>
      <Relationship Name="ColumnSpecifications">
        <Entry><Element Type="SqlIndexedColumnSpecification"><Relationship Name="Column"><Entry><References Name="[dbo].[Parent].[Id]" /></Entry></Relationship></Element></Entry>
      </Relationship>
    </Element>
    <Element Type="SqlUniqueConstraint" Name="[dbo].[UQ_Parent_Code]">
      <Relationship Name="DefiningTable"><Entry><References Name="[dbo].[Parent]" /></Entry></Relationship>
      <Relationship Name="ColumnSpecifications">
        <Entry><Element Type="SqlIndexedColumnSpecification"><Relationship Name="Column"><Entry><References Name="[dbo].[Parent].[Code]" /></Entry></Relationship></Element></Entry>
      </Relationship>
    </Element>
    <Element Type="SqlTable" Name="[sales].[Items]">
      <Relationship Name="Columns">
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[ItemId]">
            <Property Name="IsNullable" Value="False" />
            <Property Name="IsIdentity" Value="True" />
            <Property Name="IdentitySeed" Value="100" />
            <Property Name="IdentityIncrement" Value="5" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[int]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[ParentId]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[int]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[FlagNN]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[bit]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[FlagNull]">
            <Property Name="IsNullable" Value="True" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[bit]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[Price]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Property Name="Precision" Value="10" /><Property Name="Scale" Value="2" /><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[decimal]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[TagNN]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Property Name="Length" Value="4" /><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[char]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[Name]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Property Name="Length" Value="40" /><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[varchar]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[Body]">
            <Property Name="IsNullable" Value="True" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Property Name="IsMax" Value="True" /><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[nvarchar]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[Blob]">
            <Property Name="IsNullable" Value="True" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Property Name="IsMax" Value="True" /><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[varbinary]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[RowGuid]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[uniqueidentifier]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[ItemDate]">
            <Property Name="IsNullable" Value="True" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[date]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[ItemTime]">
            <Property Name="IsNullable" Value="False" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier"><Property Name="Scale" Value="3" /><Relationship Name="Type"><Entry><References ExternalSource="BuiltIns" Name="[time]" /></Entry></Relationship></Element></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlSimpleColumn" Name="[sales].[Items].[ItemXml]">
            <Property Name="IsNullable" Value="True" />
            <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlXmlTypeSpecifier" /></Entry></Relationship>
          </Element>
        </Entry>
        <Entry>
          <Element Type="SqlComputedColumn" Name="[sales].[Items].[DoublePrice]">
            <Property Name="ExpressionScript"><Value>([Price] * 2)</Value></Property>
          </Element>
        </Entry>
      </Relationship>
    </Element>
    <Element Type="SqlPrimaryKeyConstraint" Name="[sales].[PK_Items]">
      <Relationship Name="DefiningTable"><Entry><References Name="[sales].[Items]" /></Entry></Relationship>
      <Relationship Name="ColumnSpecifications">
        <Entry><Element Type="SqlIndexedColumnSpecification"><Relationship Name="Column"><Entry><References Name="[sales].[Items].[ItemId]" /></Entry></Relationship></Element></Entry>
      </Relationship>
    </Element>
    <Element Type="SqlCheckConstraint" Name="[sales].[CK_Items_Price]">
      <Property Name="CheckExpressionScript"><Value>([Price] >= 0)</Value></Property>
      <Relationship Name="DefiningTable"><Entry><References Name="[sales].[Items]" /></Entry></Relationship>
    </Element>
    <Element Type="SqlForeignKeyConstraint" Name="[sales].[FK_Items_Parent]">
      <Relationship Name="DefiningTable"><Entry><References Name="[sales].[Items]" /></Entry></Relationship>
      <Relationship Name="ForeignTable"><Entry><References Name="[dbo].[Parent]" /></Entry></Relationship>
      <Relationship Name="Columns"><Entry><References Name="[sales].[Items].[ParentId]" /></Entry></Relationship>
      <Relationship Name="ForeignColumns"><Entry><References Name="[dbo].[Parent].[Id]" /></Entry></Relationship>
    </Element>
    <Element Type="SqlIndex" Name="[sales].[Items].[IX_Items_Parent]">
      <Property Name="FilterPredicate"><Value>([FlagNN] = 1)</Value></Property>
      <Relationship Name="IndexedObject"><Entry><References Name="[sales].[Items]" /></Entry></Relationship>
      <Relationship Name="ColumnSpecifications">
        <Entry><Element Type="SqlIndexedColumnSpecification"><Relationship Name="Column"><Entry><References Name="[sales].[Items].[ParentId]" /></Entry></Relationship></Element></Entry>
      </Relationship>
      <Relationship Name="IncludedColumns">
        <Entry><References Name="[sales].[Items].[Name]" /></Entry>
      </Relationship>
    </Element>
    <Element Type="SqlView" Name="[sales].[vw_ActiveItems]">
      <Property Name="QueryScript"><Value>SELECT i.ItemId, i.Name, i.DoublePrice, i.ItemTime, p.Code AS ParentCode FROM sales.Items i JOIN dbo.Parent p ON p.Id = i.ParentId</Value></Property>
      <Annotation Type="SysCommentsObjectAnnotation">
        <Property Name="HeaderContents" Value="CREATE VIEW [sales].[vw_ActiveItems] AS" />
      </Annotation>
    </Element>
    <Element Type="SqlScalarFunction" Name="[dbo].[fn_AddTax]">
      <Property Name="BodyScript"><Value>BEGIN RETURN @x + 10; END</Value></Property>
      <Annotation Type="SysCommentsObjectAnnotation">
        <Property Name="HeaderContents" Value="CREATE FUNCTION [dbo].[fn_AddTax](@x INT) RETURNS INT AS" />
      </Annotation>
    </Element>
    <Element Type="SqlProcedure" Name="[sales].[usp_FindItem]">
      <Property Name="BodyScript"><Value>SELECT ItemId, Name FROM sales.Items WHERE ParentId = @Pid;</Value></Property>
      <Annotation Type="SysCommentsObjectAnnotation">
        <Property Name="HeaderContents" Value="CREATE PROCEDURE [sales].[usp_FindItem] @Pid INT AS" />
      </Annotation>
    </Element>
  </Model>
</DataSchemaModel>"#;

    let mut parent_bcp = Vec::new();
    for (id, code) in [(1_i32, "P-01"), (2_i32, "P-02")] {
        parent_bcp.extend_from_slice(&id.to_le_bytes());
        push_utf16_2byte(&mut parent_bcp, Some(code));
    }

    let d1 = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
    let t1 = NaiveTime::from_hms_milli_opt(14, 5, 9, 123).unwrap();
    let g1 = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
    let g2 = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();

    let item_bcp_0 = build_bacpac_item_row(&BacpacItemRow {
        id: 100,
        parent_id: 1,
        flag_nn: true,
        flag_null: Some(false),
        amt_decimal_10_2: 12345,
        tag_char4_nn: "ABCD",
        name_vc: "First",
        body_nvmax: Some("İstanbul MAX"),
        blob_vbmax: Some(&[0xDE, 0xAD, 0xBE, 0xEF]),
        row_guid: g1,
        d: d1,
        t: t1,
        xml_doc: Some("<item id=\"100\"/>"),
    });
    let item_bcp_1 = build_bacpac_item_row(&BacpacItemRow {
        id: 105,
        parent_id: 2,
        flag_nn: false,
        flag_null: None,
        amt_decimal_10_2: 50,
        tag_char4_nn: "EF",
        name_vc: "",
        body_nvmax: None,
        blob_vbmax: Some(&[]),
        row_guid: g2,
        d: d1,
        t: t1,
        xml_doc: None,
    });

    let archive = |second: &[u8]| {
        let f = File::create(&bacpac_path).unwrap();
        let mut zip = ZipWriter::new(f);
        let opt = SimpleFileOptions::default();
        zip.start_file("model.xml", opt).unwrap();
        zip.write_all(model_xml.as_bytes()).unwrap();
        zip.start_file("Data/dbo.Parent/TableData-000-00000.BCP", opt).unwrap();
        zip.write_all(&parent_bcp).unwrap();
        zip.start_file("Data/sales.Items/TableData-000-00000.BCP", opt).unwrap();
        zip.write_all(&item_bcp_0).unwrap();
        zip.start_file("Data/sales.Items/TableData-000-00001.BCP", opt).unwrap();
        zip.write_all(second).unwrap();
        zip.finish().unwrap();
    };
    archive(&item_bcp_1);

    // 1. Dry run reports CLR warning cleanly
    let out_dir = TempDirGuard::new("pockettsql_bacpac_out");
    let dry_rep = migrate_bacpac(&BacpacMigrateOptions {
        input_path: bacpac_path.clone(),
        database: Some("StoreFromBacpac".to_string()),
        data_dir: out_dir.path().to_path_buf(),
        replace: true,
        dry_run: true,
        verify: false,
        batch_size: 1000,
        strict_modules: false,
    })
    .unwrap();
    assert!(dry_rep.dry_run);
    assert!(
        dry_rep.databases[0]
            .warnings
            .iter()
            .any(|w| w.category == "unsupported_clr"),
        "expected unsupported_clr warning in dry-run"
    );

    // Fail after earlier batches commit. Reopen the original database on disk.
    {
        let engine = Engine::new(Instance::open_dir(out_dir.path()).unwrap());
        engine.open_session("master", "sa").unwrap().execute_batch("CREATE DATABASE StoreFromBacpac").unwrap();
        engine.open_session("StoreFromBacpac", "sa").unwrap()
            .execute_batch("CREATE TABLE Original(id INT); INSERT Original VALUES(42)").unwrap();
    }
    archive(&item_bcp_0);
    let failure = migrate_bacpac(&BacpacMigrateOptions {
        input_path: bacpac_path.clone(), database: Some("StoreFromBacpac".into()),
        data_dir: out_dir.path().into(), replace: true, dry_run: false, verify: true,
        batch_size: 1, strict_modules: false,
    }).unwrap_err();
    assert!(matches!(failure.number, 2627 | 2601), "{failure}");
    {
        let engine = Engine::new(Instance::open_dir(out_dir.path()).unwrap());
        let rows = engine.open_session("StoreFromBacpac", "sa").unwrap()
            .execute_batch("SELECT id FROM Original").unwrap();
        assert!(rows.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs)
            if rs.rows == vec![vec![pockettsql_types::SqlValue::Int(42)]])));
    }
    archive(&item_bcp_1);
    // 2. Full BACPAC migration + verification
    let rep = migrate_bacpac(&BacpacMigrateOptions {
        input_path: bacpac_path,
        database: Some("StoreFromBacpac".to_string()),
        data_dir: out_dir.path().to_path_buf(),
        replace: true,
        dry_run: false,
        verify: true,
        batch_size: 1,
        strict_modules: false,
    })
    .unwrap();
    assert_eq!(rep.mode, "bacpac");
    let db_res = &rep.databases[0];
    assert_eq!(db_res.modules_applied, 3);
    assert!(
        db_res
            .warnings
            .iter()
            .all(|w| w.category == "unsupported_clr" || w.category == "compatibility_level"),
        "unexpected non-CLR warnings: {:?}",
        db_res.warnings
    );
    let level: Vec<_> = db_res.warnings.iter().filter(|w| w.category == "compatibility_level").map(|w| w.message.as_str()).collect();
    assert_eq!(level, ["The source has compatibility level 170. The highest level of this version is 160."]);
    for t in &db_res.tables {
        assert!(t.verification.as_ref().unwrap().rows_matched);
    }

    // 3. Open migrated database in Engine and test view, function, SP, computed column, and identity continuation
    let inst = Instance::open_dir(out_dir.path()).unwrap();
    let engine = Engine::new(inst.clone());
    let mut sess = engine.open_session("StoreFromBacpac", "sa").unwrap();

    let v_out = sess
        .execute_batch("SELECT ItemId, Name, DoublePrice, ItemTime, ParentCode FROM sales.vw_ActiveItems ORDER BY ItemId;")
        .unwrap();
    let ExecOutput::ResultSet(vrs) = &v_out[0] else {
        panic!("expected view result");
    };
    assert_eq!(vrs.rows.len(), 2);
    assert_eq!(vrs.rows[0][3].to_display_string(), "14:05:09.123");
    assert_eq!(vrs.rows[0][4].to_display_string(), "P-01");
    assert_eq!(vrs.rows[1][1].to_display_string(), "");

    let f_out = sess.execute_batch("SELECT dbo.fn_AddTax(32);").unwrap();
    let ExecOutput::ResultSet(frs) = &f_out[0] else {
        panic!("expected fn result");
    };
    assert_eq!(frs.rows[0][0].as_i64().unwrap(), Some(42));

    let p_out = sess.execute_batch("EXEC sales.usp_FindItem @Pid = 1;").unwrap();
    let prs = p_out
        .iter()
        .find_map(|o| if let ExecOutput::ResultSet(r) = o { Some(r) } else { None })
        .expect("expected SP result");
    assert_eq!(prs.rows[0][0].as_i64().unwrap(), Some(100));

    let id_out = sess
        .execute_batch(
            "INSERT INTO sales.Items (ParentId, FlagNN, Price, TagNN, Name, RowGuid, ItemTime) VALUES (1, 1, 9.99, 'ZZZZ', 'Third', '99999999-8888-7777-6666-555555555555', '09:00:00'); SELECT CAST(SCOPE_IDENTITY() AS INT);",
        )
        .unwrap();
    let irs = id_out
        .iter()
        .find_map(|o| if let ExecOutput::ResultSet(r) = o { Some(r) } else { None })
        .expect("expected identity result");
    assert_eq!(irs.rows[0][0].as_i64().unwrap(), Some(110));

    let bacpac_conn =
        rusqlite::Connection::open(inst.parallel_read_db_path("StoreFromBacpac").unwrap())
            .unwrap();
    let bacpac_stat_cnt: i64 = bacpac_conn
        .query_row("SELECT COUNT(*) FROM __sys_table_stats;", [], |r| r.get(0))
        .unwrap();
    assert!(
        bacpac_stat_cnt >= 2,
        "expected __sys_table_stats populated after bacpac import, got {bacpac_stat_cnt}"
    );
}

#[tokio::test]
async fn live_migration_rename_db_and_exclude_table_data() {
    let src_dir = TempDirGuard::new("pockettsql_mig_rn_src");
    let (bound, _health, srv_handle) = start_server_with_options(ServerOptions {
        addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        storage: ServerStorage::Directory(src_dir.path().to_path_buf()),
        ..Default::default()
    })
    .await
    .unwrap();

    seed_live_source_server(bound.port()).await;

    let out_dir = TempDirGuard::new("pockettsql_mig_rn_out");
    let mut rename_dbs = std::collections::HashMap::new();
    rename_dbs.insert("ShopDb".to_string(), "ShopRenamed".to_string());

    let report = migrate_live(&LiveMigrateOptions {
        source: format!(
            "Server=127.0.0.1,{};User Id=sa;Password=;Encrypt=Disable",
            bound.port()
        ),
        databases: vec!["ShopDb".to_string()],
        all_user_dbs: false,
        data_dir: out_dir.path().to_path_buf(),
        replace: true,
        dry_run: false,
        verify: true,
        batch_size: 500,
        rename_dbs,
        exclude_table_data: vec!["sales.Orders".to_string()],
        ..Default::default()
    })
    .await
    .unwrap();

    assert_eq!(report.databases.len(), 1);
    let db_res = &report.databases[0];
    assert_eq!(db_res.database, "ShopRenamed");
    assert!(
        db_res
            .warnings
            .iter()
            .any(|w| w.category == "data_excluded" && w.object_name == "sales.Orders"),
        "expected data_excluded warning for sales.Orders, got {:?}",
        db_res.warnings
    );

    let inst = pockettsql_catalog::Instance::open_dir(out_dir.path()).unwrap();
    let eng = pockettsql_engine::Engine::new(inst);
    let mut sess = eng.open_session("ShopRenamed", "sa").unwrap();
    let out = sess
        .execute_batch("SELECT COUNT(*) FROM sales.Orders; SELECT COUNT(*) FROM sales.Customers;")
        .unwrap();
    let rss: Vec<_> = out
        .into_iter()
        .filter_map(|o| match o {
            pockettsql_types::ExecOutput::ResultSet(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(rss[0].rows[0][0].as_i64().unwrap(), Some(0));
    assert!(rss[1].rows[0][0].as_i64().unwrap().is_some_and(|n| n > 0));

    srv_handle.abort();
}

#[test]
fn archive_preflight_rejects_unmapped_ambiguous_or_truncated_input_before_replace() {
    let dir = TempDirGuard::new("bcp_preflight");
    let input_path = dir.path().join("broken.bacpac");
    let data_dir = dir.path().join("untouched");
    let table = r#"<Element Type="SqlTable" Name="[dbo].[T]">
        <Relationship Name="Columns"><Entry><Element Type="SqlSimpleColumn" Name="[dbo].[T].[id]">
        <Relationship Name="TypeSpecifier"><Entry><Element Type="SqlTypeSpecifier">
        <Relationship Name="Type"><Entry><References Name="[int]"/></Entry></Relationship>
        </Element></Entry></Relationship></Element></Entry></Relationship></Element>"#;
    for (extra, member, message) in [
        ("", "Data/dbo.Missing/1.BCP", "Unmapped"),
        (table, "Data/dbo.T/1.BCP", "Ambiguous"),
        ("", "Data/dbo.T/1.BCP", "Unexpected EOF"),
    ] {
        let mut zip = ZipWriter::new(File::create(&input_path).unwrap());
        let opt = SimpleFileOptions::default();
        zip.start_file("model.xml", opt).unwrap();
        write!(zip, "<DataSchemaModel><Model>{table}{extra}</Model></DataSchemaModel>").unwrap();
        zip.start_file(member, opt).unwrap();
        zip.write_all(&[4, 1]).unwrap();
        zip.finish().unwrap();
        for dry_run in [true, false] {
            let err = migrate_bacpac(&BacpacMigrateOptions {
                input_path: input_path.clone(),
                database: Some("Existing".into()),
                data_dir: data_dir.clone(),
                replace: true,
                dry_run,
                verify: false,
                batch_size: 1,
                strict_modules: false,
            }).unwrap_err();
            assert!(err.to_string().contains(message), "{err}");
            assert!(!data_dir.exists());
        }
    }
}

#[tokio::test]
async fn migration_orders_foreign_keys_and_preflights_before_replacement() {
    let dir = TempDirGuard::new("pql_fk_order");
    let (addr, _, server) = start_server_with_options(ServerOptions {
        addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        storage: ServerStorage::Directory(dir.path().join("source")),
        ..Default::default()
    }).await.unwrap();
    let source = format!("Server=127.0.0.1,{};User Id=sa;Password=;Encrypt=Disable", addr.port());
    let mut client = TdsClient::connect(TdsClientConfig::parse(&source).unwrap()).await.unwrap();
    for sql in [
        "CREATE DATABASE Chain", "USE Chain",
        "CREATE TABLE Countdown(id INT IDENTITY(4,-3), v INT)",
        "INSERT Countdown(v) VALUES(1),(2),(3),(4)",
        "DELETE FROM Countdown WHERE v=4",
        "CREATE TABLE Z(id INT PRIMARY KEY)",
        "CREATE TABLE M(id INT PRIMARY KEY, z INT REFERENCES Z(id))",
        "CREATE TABLE A(id INT PRIMARY KEY, m INT REFERENCES M(id))",
        "INSERT Z VALUES(1)", "INSERT M VALUES(2,1)", "INSERT A VALUES(3,2)",
    ] {
        client.query(sql).await.unwrap();
    }
    let mut opts = LiveMigrateOptions {
        source, databases: vec!["Chain".into()], data_dir: dir.path().join("target"),
        replace: true, verify: true, ..Default::default()
    };
    migrate_live(&opts).await.unwrap();
    {
        let engine = Engine::new(Instance::open_dir(&opts.data_dir).unwrap());
        let mut session = engine.open_session("Chain", "sa").unwrap();
        let rows = session.execute_batch("INSERT Countdown(v) VALUES(5); SELECT id FROM Countdown WHERE v=5").unwrap();
        assert!(rows.iter().any(|o| matches!(o, ExecOutput::ResultSet(rs)
            if rs.rows == vec![vec![pockettsql_types::SqlValue::Int(-8)]])), "{rows:?}");
        for sql in ["DELETE FROM Z", "DELETE FROM M", "INSERT A VALUES(7,42)"] {
            assert_eq!(session.execute_batch(sql).expect_err(sql).number, 547);
        }
    }
    opts.data_dir = dir.path().join("untouched");
    opts.databases.push("Chain".into());
    assert!(migrate_live(&opts).await.unwrap_err().to_string().contains("Multiple sources"));
    opts.databases.pop();
    client.query("ALTER TABLE A NOCHECK CONSTRAINT ALL").await.unwrap();
    assert!(migrate_live(&opts).await.unwrap_err().to_string().contains("disabled or untrusted"));
    assert!(!opts.data_dir.exists());
    server.abort();
}
