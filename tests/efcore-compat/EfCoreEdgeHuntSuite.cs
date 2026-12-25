using System.Data;
using Dapper;
using Microsoft.Data.SqlClient;
using Microsoft.Data.SqlClient.Server;
using Microsoft.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore.Infrastructure;
using Microsoft.EntityFrameworkCore.Migrations;
using Xunit;
using Xunit.Abstractions;

namespace EfCoreCompat;

[Flags]
public enum FeatureFlags
{
    None = 0,
    Read = 1,
    Write = 2,
    Admin = 4,
    Audit = 8,
}

public sealed class EdgeHuntDbContext(DbContextOptions<EdgeHuntDbContext> options) : DbContext(options)
{
    public DbSet<HuntRecord> HuntRecords => Set<HuntRecord>();
    public DbSet<TemporalDoc> TemporalDocs => Set<TemporalDoc>();
    public DbSet<CustomIdRow> CustomIdRows => Set<CustomIdRow>();
    public DbSet<BaseTptEntity> BaseTptEntities => Set<BaseTptEntity>();
    public DbSet<DerivedTptEntity> DerivedTptEntities => Set<DerivedTptEntity>();

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.Entity<HuntRecord>(b =>
        {
            b.ToTable("HuntRecords");
            b.HasKey(x => x.Id);
            b.Property(x => x.Name).HasMaxLength(80).IsRequired();
            b.Property(x => x.Price).HasPrecision(18, 4);
            b.Property(x => x.Qty);
            b.Property(x => x.LineTotal).HasPrecision(18, 4).HasComputedColumnSql("[Price] * [Qty]", stored: false);
            b.Property(x => x.DbNameDefault).HasMaxLength(128).HasDefaultValueSql("DB_NAME()");
            b.HasIndex(x => new { x.Category, x.Price }).IsDescending(false, true).HasFillFactor(80);
            b.ComplexCollection(x => x.Steps, cb => cb.ToJson());
        });

        modelBuilder.Entity<TemporalDoc>(b =>
        {
            b.ToTable("TemporalDocs", tb => tb.IsTemporal());
            b.HasKey(x => x.Id);
            b.Property(x => x.Title).HasMaxLength(100).IsRequired();
        });

        modelBuilder.Entity<CustomIdRow>(b =>
        {
            b.ToTable("CustomIdRows");
            b.HasKey(x => x.Id);
            b.Property(x => x.Id).UseIdentityColumn(seed: 1000, increment: 7);
            b.Property(x => x.Label).HasMaxLength(40).IsRequired();
        });

        modelBuilder.Entity<BaseTptEntity>(b =>
        {
            b.ToTable("BaseTptEntities");
            b.HasKey(x => x.Id);
            b.Property(x => x.CommonName).HasMaxLength(60).IsRequired();
        });
        modelBuilder.Entity<DerivedTptEntity>(b =>
        {
            b.ToTable("DerivedTptEntities");
            b.Property(x => x.ExtraScore);
        });
    }
}

public sealed class WorkflowStep
{
    public string Name { get; set; } = "";
    public int Order { get; set; }
}

public sealed class HuntRecord
{
    public int Id { get; set; }
    public Guid SortKey { get; set; }
    public string Category { get; set; } = "";
    public string Name { get; set; } = "";
    public string RawDateStr { get; set; } = "";
    public FeatureFlags Flags { get; set; }
    public decimal Price { get; set; }
    public int Qty { get; set; }
    public decimal LineTotal { get; private set; }
    public double Metric { get; set; }
    public DateTime StartUtc { get; set; }
    public DateTime EndUtc { get; set; }
    public string DbNameDefault { get; set; } = "";
    public List<WorkflowStep> Steps { get; set; } = [];
}

public sealed class TemporalDoc
{
    public int Id { get; set; }
    public string Title { get; set; } = "";
    public int Version { get; set; }
}

public sealed class CustomIdRow
{
    public long Id { get; set; }
    public string Label { get; set; } = "";
}

public class BaseTptEntity
{
    public int Id { get; set; }
    public string CommonName { get; set; } = "";
}

public sealed class DerivedTptEntity : BaseTptEntity
{
    public int ExtraScore { get; set; }
}

// Migration testing cross-schema RenameTable (ALTER SCHEMA ... TRANSFER ...) + descending index
public sealed class SchemaTransferMigDbContext(DbContextOptions<SchemaTransferMigDbContext> options) : DbContext(options);

[DbContext(typeof(SchemaTransferMigDbContext))]
[Migration("20260501000001_InitTransfer")]
public sealed class TransferMig01 : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.EnsureSchema("archive");
        mb.CreateTable(
            name: "Events",
            schema: "dbo",
            columns: t => new
            {
                Id = t.Column<int>(nullable: false).Annotation("SqlServer:Identity", "1, 1"),
                Kind = t.Column<string>(maxLength: 40, nullable: false),
                Score = t.Column<int>(nullable: false),
            },
            constraints: t => t.PrimaryKey("PK_Events", x => x.Id));

        mb.CreateIndex(
            name: "IX_Events_Kind_ScoreDesc",
            schema: "dbo",
            table: "Events",
            columns: ["Kind", "Score"],
            descending: [false, true]);
    }

    protected override void Down(MigrationBuilder mb) => mb.DropTable("Events", "dbo");
}

[DbContext(typeof(SchemaTransferMigDbContext))]
[Migration("20260502000002_MoveToArchive")]
public sealed class TransferMig02 : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.RenameTable(
            name: "Events",
            schema: "dbo",
            newName: "ArchivedEvents",
            newSchema: "archive");
    }

    protected override void Down(MigrationBuilder mb)
    {
        mb.RenameTable(
            name: "ArchivedEvents",
            schema: "archive",
            newName: "Events",
            newSchema: "dbo");
    }
}

public sealed class TemporalMigDbContext(DbContextOptions<TemporalMigDbContext> options) : DbContext(options);

[DbContext(typeof(TemporalMigDbContext))]
[Migration("20260601000001_CreateTemporal")]
public sealed class TemporalMig01 : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.CreateTable(
            name: "Contracts",
            columns: t => new
            {
                Id = t.Column<int>(nullable: false).Annotation("SqlServer:Identity", "1, 1"),
                Title = t.Column<string>(maxLength: 80, nullable: false),
                PeriodEnd = t.Column<DateTime>(type: "datetime2", nullable: false)
                    .Annotation("SqlServer:IsTemporal", true)
                    .Annotation("SqlServer:TemporalHistoryTableName", "ContractsHistory")
                    .Annotation("SqlServer:TemporalHistoryTableSchema", null)
                    .Annotation("SqlServer:TemporalPeriodEndColumnName", "PeriodEnd")
                    .Annotation("SqlServer:TemporalPeriodStartColumnName", "PeriodStart"),
                PeriodStart = t.Column<DateTime>(type: "datetime2", nullable: false)
                    .Annotation("SqlServer:IsTemporal", true)
                    .Annotation("SqlServer:TemporalHistoryTableName", "ContractsHistory")
                    .Annotation("SqlServer:TemporalHistoryTableSchema", null)
                    .Annotation("SqlServer:TemporalPeriodEndColumnName", "PeriodEnd")
                    .Annotation("SqlServer:TemporalPeriodStartColumnName", "PeriodStart"),
            },
            constraints: t => t.PrimaryKey("PK_Contracts", x => x.Id))
            .Annotation("SqlServer:IsTemporal", true)
            .Annotation("SqlServer:TemporalHistoryTableName", "ContractsHistory")
            .Annotation("SqlServer:TemporalHistoryTableSchema", null)
            .Annotation("SqlServer:TemporalPeriodEndColumnName", "PeriodEnd")
            .Annotation("SqlServer:TemporalPeriodStartColumnName", "PeriodStart");
    }

    protected override void Down(MigrationBuilder mb)
    {
        mb.DropTable(name: "Contracts")
            .Annotation("SqlServer:IsTemporal", true)
            .Annotation("SqlServer:TemporalHistoryTableName", "ContractsHistory")
            .Annotation("SqlServer:TemporalHistoryTableSchema", null)
            .Annotation("SqlServer:TemporalPeriodEndColumnName", "PeriodEnd")
            .Annotation("SqlServer:TemporalPeriodStartColumnName", "PeriodStart");
    }
}

[DbContext(typeof(TemporalMigDbContext))]
[Migration("20260602000002_AddContractStatus")]
public sealed class TemporalMig02 : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.AddColumn<string>(
            name: "Status",
            table: "Contracts",
            maxLength: 20,
            nullable: false,
            defaultValue: "New");
    }

    protected override void Down(MigrationBuilder mb)
    {
        mb.DropColumn(name: "Status", table: "Contracts");
    }
}

[Collection("OrmCompat")]
public sealed class EfCoreEdgeHuntSuite(OrmServerFixture fx, ITestOutputHelper log)
{
    [Fact]
    public async Task Hunt_Bitwise_GuidOrder_DateDiff_Math_DataLength_PatIndex_ComputedUpdate_ComplexCollection_TagWith()
    {
        var result = await fx.RunDualAsync("EfHunt1", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<EdgeHuntDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new EdgeHuntDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            var g1 = Guid.Parse("ffffffff-0000-0000-0000-000000000001"); // byte10..15 = ...01 (smallest in SQL Server!)
            var g2 = Guid.Parse("00000000-0000-0000-0000-000000000002"); // byte10..15 = ...02
            var g3 = Guid.Parse("11111111-0000-0000-0000-000000000003"); // byte10..15 = ...03 (largest in SQL Server!)

            var r1 = new HuntRecord
            {
                SortKey = g3, Category = "A", Name = "alpha  ", RawDateStr = "2026-05-01",
                Flags = FeatureFlags.Read | FeatureFlags.Admin, Price = 10.50m, Qty = 3, Metric = 16.0,
                StartUtc = new DateTime(2026, 1, 1, 8, 0, 0), EndUtc = new DateTime(2026, 1, 1, 10, 30, 45),
                Steps = [new WorkflowStep { Name = "parse", Order = 1 }, new WorkflowStep { Name = "exec", Order = 2 }]
            };
            var r2 = new HuntRecord
            {
                SortKey = g1, Category = "A", Name = "beta_123", RawDateStr = "not-a-date",
                Flags = FeatureFlags.Read | FeatureFlags.Write, Price = 20.25m, Qty = 2, Metric = 9.0,
                StartUtc = new DateTime(2026, 1, 1, 0, 0, 0), EndUtc = new DateTime(2026, 3, 15, 0, 0, 0),
                Steps = [new WorkflowStep { Name = "init", Order = 1 }]
            };
            var r3 = new HuntRecord
            {
                SortKey = g2, Category = "B", Name = "gamma", RawDateStr = "2025-12-31",
                Flags = FeatureFlags.Audit | FeatureFlags.Admin, Price = 5.00m, Qty = 4, Metric = 25.0,
                StartUtc = new DateTime(2025, 1, 1, 0, 0, 0), EndUtc = new DateTime(2026, 1, 1, 0, 0, 0),
                Steps = []
            };
            ctx.HuntRecords.AddRange(r1, r2, r3);
            ctx.CustomIdRows.AddRange(new CustomIdRow { Label = "x" }, new CustomIdRow { Label = "y" }, new CustomIdRow { Label = "z" });
            ctx.DerivedTptEntities.AddRange(
                new DerivedTptEntity { CommonName = "D1", ExtraScore = 10 },
                new DerivedTptEntity { CommonName = "D2", ExtraScore = 20 });
            await ctx.SaveChangesAsync();

            var initialLineTotal = r1.LineTotal; // 31.5000
            // Updating Qty must recompute LineTotal via OUTPUT INSERTED.[LineTotal]
            r1.Qty = 5;
            await ctx.SaveChangesAsync();
            var updatedLineTotal = r1.LineTotal; // 52.5000

            // ExecuteUpdate on TPT derived entity (sets column in derived table while filtering on base table!)
            var tptUpdated = await ctx.DerivedTptEntities
                .TagWith("TPT ExecuteUpdate\nsecond line")
                .Where(d => d.CommonName == "D2")
                .ExecuteUpdateAsync(s => s.SetProperty(d => d.ExtraScore, d => d.ExtraScore + 100));

            await using var r = new EdgeHuntDbContext(opts);

            // SQL Server uniqueidentifier ORDER BY (bytes 10..15 first!)
            var guidOrdered = await r.HuntRecords
                .TagWith("Guid Order Check")
                .OrderBy(x => x.SortKey)
                .Select(x => x.Name)
                .ToListAsync();

            // Bitwise flags + DateDiff + Math + DataLength + PatIndex + IsDate + ComplexCollection
            var adminsQuery = r.HuntRecords
                .Where(x => (x.Flags & FeatureFlags.Admin) != 0)
                .OrderBy(x => x.Id)
                .Select(x => new
                {
                    x.Name,
                    FlagOr = (int)(x.Flags | FeatureFlags.Write),
                    FlagXor = (int)(x.Flags ^ FeatureFlags.Admin),
                    DataLen = EF.Functions.DataLength(x.RawDateStr),
                    StrLen = x.Name.Length,
                    PatIdx = EF.Functions.PatIndex("%[0-9]%", x.RawDateStr),
                    PatIdxShort = (int)EF.Functions.PatIndex("%[0-9]%", x.Name),
                    ValidDate = EF.Functions.IsDate(x.RawDateStr),
                    DiffMin = EF.Functions.DateDiffMinute(x.StartUtc, x.EndUtc),
                    DiffSec = EF.Functions.DateDiffSecond(x.StartUtc, x.EndUtc),
                    DiffYear = EF.Functions.DateDiffYear(x.StartUtc, x.EndUtc),
                    SqrtM = Math.Sqrt(x.Metric),
                    StepCount = x.Steps.Count,
                    HasExecStep = x.Steps.Any(s => s.Name == "exec"),
                    DbDefaultNonEmpty = x.DbNameDefault.Length > 0,
                });
            var admins = await adminsQuery.ToListAsync();

            // Conditional aggregate in GroupBy
            var condGroup = await r.HuntRecords
                .GroupBy(x => x.Category)
                .OrderBy(g => g.Key)
                .Select(g => new
                {
                    Category = g.Key,
                    Total = g.Count(),
                    AdminCount = g.Count(x => (x.Flags & FeatureFlags.Admin) != 0),
                    BigSum = g.Where(x => x.Price >= 10m).Sum(x => x.Price),
                })
                .ToListAsync();

            var customIds = await r.CustomIdRows.OrderBy(x => x.Id).Select(x => x.Id).ToListAsync();
            var d2Score = await r.DerivedTptEntities.Where(d => d.CommonName == "D2").Select(d => d.ExtraScore).SingleAsync();

            return new
            {
                initialLineTotal,
                updatedLineTotal,
                tptUpdated,
                d2Score,
                guidOrdered,
                admins,
                condGroup,
                customIds,
            };
        }, log);

        Assert.Equal(31.5000m, result.initialLineTotal);
        Assert.Equal(52.5000m, result.updatedLineTotal);
        Assert.Equal(["beta_123", "gamma", "alpha  "], result.guidOrdered);
        Assert.Equal([1000L, 1007L, 1014L], result.customIds);
        Assert.Equal(120, result.d2Score);
    }

    [Fact]
    public async Task Hunt_Migration_CrossSchemaRenameTable_AlterSchemaTransfer_And_DescendingIndex()
    {
        var result = await fx.RunDualAsync("EfTransfer", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<SchemaTransferMigDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new SchemaTransferMigDbContext(opts);
            var migrator = ctx.GetService<IMigrator>();

            await migrator.MigrateAsync("20260501000001_InitTransfer");
            await ctx.Database.ExecuteSqlRawAsync("INSERT INTO [dbo].[Events] ([Kind], [Score]) VALUES (N'A', 10), (N'A', 30), (N'B', 20);");

            // Move dbo.Events -> archive.ArchivedEvents (ALTER SCHEMA [archive] TRANSFER [dbo].[Events] + sp_rename!)
            await ctx.Database.MigrateAsync();

            var rows = await ctx.Database
                .SqlQueryRaw<EventRow>("SELECT [Kind], [Score] FROM [archive].[ArchivedEvents] ORDER BY [Kind] ASC, [Score] DESC")
                .ToListAsync();

            // Rollback back to dbo.Events
            await migrator.MigrateAsync("20260501000001_InitTransfer");
            var backCount = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM [dbo].[Events]")
                .SingleAsync();

            return new { rows, backCount };
        }, log);

        Assert.Equal(3, result.rows.Count);
        Assert.Equal(30, result.rows[0].Score);
        Assert.Equal(3, result.backCount);
    }

    [Fact]
    public async Task Hunt_TemporalTable_IsTemporal_Create_Update_Delete_TemporalAll()
    {
        var result = await fx.RunDualAsync("EfTemporal", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<EdgeHuntDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new EdgeHuntDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            var doc = new TemporalDoc { Title = "v1", Version = 1 };
            ctx.TemporalDocs.Add(doc);
            await ctx.SaveChangesAsync();

            doc.Title = "v2";
            doc.Version = 2;
            await ctx.SaveChangesAsync();

            var history = await ctx.TemporalDocs
                .TemporalAll()
                .Where(d => d.Id == doc.Id)
                .OrderBy(d => d.Version)
                .Select(d => new { d.Title, d.Version })
                .ToListAsync();

            return new { history };
        }, log);

        Assert.Equal(2, result.history.Count);
    }

    [Fact]
    public async Task Hunt_Dapper_SqlDataRecord_Tvp_And_BulkCopyKeepIdentityFireTriggers()
    {
        var result = await fx.RunDualAsync("DapBulkRec", async (connStr, _) =>
        {
            await using var conn = new SqlConnection(connStr);
            await conn.OpenAsync();

            await conn.ExecuteAsync("""
                CREATE TYPE dbo.IdNameTvp AS TABLE (Id INT NOT NULL, Name NVARCHAR(50) NOT NULL);
                CREATE TABLE dbo.KeepIdTarget (
                    Id INT IDENTITY(1,1) PRIMARY KEY,
                    Name NVARCHAR(50) NOT NULL CHECK (LEN(Name) >= 2)
                );
                CREATE TABLE dbo.KeepIdLog (InsertedId INT NOT NULL, Name NVARCHAR(50) NOT NULL);
                """);
            await conn.ExecuteAsync("""
                CREATE TRIGGER dbo.TR_KeepId ON dbo.KeepIdTarget AFTER INSERT AS
                BEGIN
                    SET NOCOUNT ON;
                    INSERT INTO dbo.KeepIdLog (InsertedId, Name) SELECT Id, Name FROM inserted;
                END
                """);

            // Streaming IEnumerable<SqlDataRecord> TVP with SqlCommand/Dapper
            static IEnumerable<SqlDataRecord> MakeRecords()
            {
                var meta = new[]
                {
                    new SqlMetaData("Id", SqlDbType.Int),
                    new SqlMetaData("Name", SqlDbType.NVarChar, 50),
                };
                foreach (var (id, name) in new[] { (10, "Ten"), (20, "Twenty"), (30, "Thirty") })
                {
                    var rec = new SqlDataRecord(meta);
                    rec.SetInt32(0, id);
                    rec.SetString(1, name);
                    yield return rec;
                }
            }

            await using var tvpCmd = new SqlCommand("SELECT SUM(Id) AS SumId, COUNT(*) AS Cnt FROM @T", conn);
            var tvpParam = tvpCmd.Parameters.AddWithValue("@T", MakeRecords());
            tvpParam.SqlDbType = SqlDbType.Structured;
            tvpParam.TypeName = "dbo.IdNameTvp";
            int sumId, cnt;
            await using (var rdr = await tvpCmd.ExecuteReaderAsync())
            {
                await rdr.ReadAsync();
                sumId = rdr.GetInt32(0);
                cnt = rdr.GetInt32(1);
            }

            // SqlBulkCopy with KeepIdentity | CheckConstraints | FireTriggers
            var dt = new DataTable();
            dt.Columns.Add("Id", typeof(int));
            dt.Columns.Add("Name", typeof(string));
            dt.Rows.Add(500, "FiveHundred");
            dt.Rows.Add(600, "SixHundred");
            using (var bulk = new SqlBulkCopy(conn, SqlBulkCopyOptions.KeepIdentity | SqlBulkCopyOptions.CheckConstraints | SqlBulkCopyOptions.FireTriggers, null))
            {
                bulk.DestinationTableName = "dbo.KeepIdTarget";
                bulk.ColumnMappings.Add("Id", "Id");
                bulk.ColumnMappings.Add("Name", "Name");
                await bulk.WriteToServerAsync(dt);
            }

            var targetRows = (await conn.QueryAsync<(int Id, string Name)>("SELECT Id, Name FROM dbo.KeepIdTarget ORDER BY Id"))
                .Select(r => new { r.Id, r.Name }).ToList();
            var triggerLogs = (await conn.QueryAsync<(int InsertedId, string Name)>("SELECT InsertedId, Name FROM dbo.KeepIdLog ORDER BY InsertedId"))
                .Select(r => new { r.InsertedId, r.Name }).ToList();

            return new { sumId, cnt, targetRows, triggerLogs };
        }, log);

        Assert.Equal(60, result.sumId);
        Assert.Equal(3, result.cnt);
        Assert.Equal(2, result.targetRows.Count);
        Assert.Equal(500, result.targetRows[0].Id);
        Assert.Equal("FiveHundred", result.targetRows[0].Name);
        Assert.Equal(2, result.triggerLogs.Count);
        Assert.Equal(500, result.triggerLogs[0].InsertedId);
        Assert.Equal("SixHundred", result.triggerLogs[1].Name);
    }

    [Fact]
    public async Task Hunt_SqlBulkCopy_FireTriggers_FullMatrix_Default_RowVersion_Rollback_ZeroRows_InsteadOf()
    {
        var result = await fx.RunDualAsync("BulkTrigMat", async (connStr, _) =>
        {
            await using var conn = new SqlConnection(connStr);
            await conn.OpenAsync();

            await conn.ExecuteAsync("""
                CREATE TABLE dbo.BTarget (
                    Id INT IDENTITY(10, 2) PRIMARY KEY,
                    Code NVARCHAR(20) NOT NULL,
                    Tag NVARCHAR(20) NOT NULL DEFAULT N'def-tag',
                    DoubleId AS (Id * 2),
                    Rv ROWVERSION
                );
                CREATE TABLE dbo.BAudit (
                    Seq INT IDENTITY(1,1) PRIMARY KEY,
                    EventKind NVARCHAR(20) NOT NULL,
                    RowCnt INT NOT NULL,
                    InsertedId INT NULL,
                    Code NVARCHAR(20) NULL,
                    Tag NVARCHAR(20) NULL,
                    DoubleId INT NULL,
                    RvLen INT NULL
                );
                """);
            await conn.ExecuteAsync("""
                CREATE TRIGGER dbo.TR_BTarget ON dbo.BTarget AFTER INSERT AS
                BEGIN
                    DECLARE @rc INT = @@ROWCOUNT;
                    SET NOCOUNT ON;
                    IF EXISTS (SELECT 1 FROM inserted WHERE Code = N'ABORT')
                    BEGIN
                        ROLLBACK TRANSACTION;
                        RETURN;
                    END
                    INSERT INTO dbo.BAudit (EventKind, RowCnt, InsertedId, Code, Tag, DoubleId, RvLen)
                    SELECT N'INS', @rc, Id, Code, Tag, DoubleId, DATALENGTH(Rv) FROM inserted;
                    IF NOT EXISTS (SELECT 1 FROM inserted)
                        INSERT INTO dbo.BAudit (EventKind, RowCnt) VALUES (N'EMPTY', @rc);
                END
                """);

            static DataTable MakeDt(params string[] codes)
            {
                var dt = new DataTable();
                dt.Columns.Add("Code", typeof(string));
                foreach (var c in codes) dt.Rows.Add(c);
                return dt;
            }

            // 1. Default SqlBulkCopy (NO FireTriggers) -> trigger must NOT fire
            using (var bulk = new SqlBulkCopy(conn))
            {
                bulk.DestinationTableName = "dbo.BTarget";
                bulk.ColumnMappings.Add("Code", "Code");
                await bulk.WriteToServerAsync(MakeDt("NO_TRIG"));
            }
            var auditAfterNoTrig = await conn.ExecuteScalarAsync<int>("SELECT COUNT(*) FROM dbo.BAudit");

            // 2. With FireTriggers -> trigger fires with generated identity, default, computed, rowversion, @@ROWCOUNT=2
            using (var bulk = new SqlBulkCopy(conn, SqlBulkCopyOptions.FireTriggers, null))
            {
                bulk.DestinationTableName = "dbo.BTarget";
                bulk.ColumnMappings.Add("Code", "Code");
                await bulk.WriteToServerAsync(MakeDt("WITH_A", "WITH_B"));
            }

            // 3. With FireTriggers + 0 rows
            using (var bulk = new SqlBulkCopy(conn, SqlBulkCopyOptions.FireTriggers, null))
            {
                bulk.DestinationTableName = "dbo.BTarget";
                bulk.ColumnMappings.Add("Code", "Code");
                await bulk.WriteToServerAsync(MakeDt());
            }

            // 4. With FireTriggers inside explicit transaction that rolls back -> neither target nor audit keeps rows
            await using (var tx = (SqlTransaction)await conn.BeginTransactionAsync())
            {
                using (var bulk = new SqlBulkCopy(conn, SqlBulkCopyOptions.FireTriggers, tx))
                {
                    bulk.DestinationTableName = "dbo.BTarget";
                    bulk.ColumnMappings.Add("Code", "Code");
                    await bulk.WriteToServerAsync(MakeDt("TX_ROLLBACK"));
                }
                await tx.RollbackAsync();
            }

            // 5. With FireTriggers where trigger executes ROLLBACK TRANSACTION -> error 3609 and 0 rows added
            int abortErrNum = 0;
            try
            {
                using var bulk = new SqlBulkCopy(conn, SqlBulkCopyOptions.FireTriggers, null);
                bulk.DestinationTableName = "dbo.BTarget";
                bulk.ColumnMappings.Add("Code", "Code");
                await bulk.WriteToServerAsync(MakeDt("OK_BEFORE_ABORT", "ABORT"));
            }
            catch (SqlException ex)
            {
                abortErrNum = ex.Number;
            }

            // 6. INSTEAD OF INSERT trigger + FireTriggers
            await conn.ExecuteAsync("""
                CREATE TABLE dbo.InsteadBase (Id INT PRIMARY KEY, Val NVARCHAR(30) NOT NULL);
                CREATE TABLE dbo.InsteadRedirect (Id INT PRIMARY KEY, Val NVARCHAR(30) NOT NULL);
                """);
            await conn.ExecuteAsync("""
                CREATE TRIGGER dbo.TR_Instead ON dbo.InsteadBase INSTEAD OF INSERT AS
                BEGIN
                    SET NOCOUNT ON;
                    INSERT INTO dbo.InsteadRedirect (Id, Val)
                    SELECT Id, N'RED:' + Val FROM inserted;
                END
                """);
            var dtInstead = new DataTable();
            dtInstead.Columns.Add("Id", typeof(int));
            dtInstead.Columns.Add("Val", typeof(string));
            dtInstead.Rows.Add(1, "One");
            dtInstead.Rows.Add(2, "Two");
            using (var bulk = new SqlBulkCopy(conn, SqlBulkCopyOptions.FireTriggers, null))
            {
                bulk.DestinationTableName = "dbo.InsteadBase";
                bulk.ColumnMappings.Add("Id", "Id");
                bulk.ColumnMappings.Add("Val", "Val");
                await bulk.WriteToServerAsync(dtInstead);
            }

            var targetCodes = (await conn.QueryAsync<string>("SELECT Code FROM dbo.BTarget ORDER BY Id")).ToList();
            var auditRows = (await conn.QueryAsync<(string EventKind, int RowCnt, int? InsertedId, string? Code, string? Tag, int? DoubleId, int? RvLen)>(
                "SELECT EventKind, RowCnt, InsertedId, Code, Tag, DoubleId, RvLen FROM dbo.BAudit ORDER BY Seq"))
                .Select(a => new { a.EventKind, a.RowCnt, a.InsertedId, a.Code, a.Tag, a.DoubleId, a.RvLen }).ToList();
            var insteadBaseCount = await conn.ExecuteScalarAsync<int>("SELECT COUNT(*) FROM dbo.InsteadBase");
            var insteadRedir = (await conn.QueryAsync<(int Id, string Val)>("SELECT Id, Val FROM dbo.InsteadRedirect ORDER BY Id"))
                .Select(r => new { r.Id, r.Val }).ToList();

            return new
            {
                auditAfterNoTrig,
                abortErrNum,
                targetCodes,
                auditRows,
                insteadBaseCount,
                insteadRedir,
            };
        }, log);

        Assert.Equal(0, result.auditAfterNoTrig);
        Assert.Equal(3609, result.abortErrNum);
        Assert.Equal(["NO_TRIG", "WITH_A", "WITH_B"], result.targetCodes);
        Assert.Equal(2, result.auditRows.Count);
        Assert.Equal(8, result.auditRows[0].RvLen);
        Assert.Equal("def-tag", result.auditRows[0].Tag);
        Assert.Equal(0, result.insteadBaseCount);
        Assert.Equal(2, result.insteadRedir.Count);
    }

    [Fact]
    public async Task Hunt_TemporalTable_Migration_Create_AddColumn_DeleteHistory_And_DropRollback()
    {
        var result = await fx.RunDualAsync("EfTempMig", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<TemporalMigDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new TemporalMigDbContext(opts);
            var migrator = ctx.GetService<IMigrator>();

            // Apply migration 1: creates system-versioned temporal table
            await migrator.MigrateAsync("20260601000001_CreateTemporal");
            await ctx.Database.ExecuteSqlRawAsync("INSERT INTO [dbo].[Contracts] ([Title]) VALUES (N'Draft');");
            await ctx.Database.ExecuteSqlRawAsync("UPDATE [dbo].[Contracts] SET [Title] = N'Signed' WHERE [Id] = 1;");

            // Apply migration 2: adds column to live temporal table (mirrors onto history table!)
            await ctx.Database.MigrateAsync();
            await ctx.Database.ExecuteSqlRawAsync("UPDATE [dbo].[Contracts] SET [Status] = N'Active' WHERE [Id] = 1;");
            await ctx.Database.ExecuteSqlRawAsync("DELETE FROM [dbo].[Contracts] WHERE [Id] = 1;");

            var allVersions = await ctx.Database
                .SqlQueryRaw<ContractVersionRow>("SELECT [Title], [Status] FROM [dbo].[Contracts] FOR SYSTEM_TIME ALL ORDER BY [PeriodStart]")
                .ToListAsync();
            var liveCount = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM [dbo].[Contracts]")
                .SingleAsync();

            // Rollback all the way to "0" -> emits ALTER TABLE SET (SYSTEM_VERSIONING = OFF) + DROP TABLE + DROP History!
            await migrator.MigrateAsync("0");
            var tablesLeft = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM sys.tables WHERE name IN (N'Contracts', N'ContractsHistory')")
                .SingleAsync();

            return new { versionCount = allVersions.Count, titles = allVersions.Select(v => v.Title).ToList(), liveCount, tablesLeft };
        }, log);

        Assert.Equal(3, result.versionCount);
        Assert.Equal(["Draft", "Signed", "Signed"], result.titles);
        Assert.Equal(0, result.liveCount);
        Assert.Equal(0, result.tablesLeft);
    }

    [Fact]
    public async Task Hunt_ConnectionPooling_SpResetConnection_EfCore_And_Dapper()
    {
        var result = await fx.RunDualAsync("EfPoolReset", async (connStr, _) =>
        {
            var pooledCs = new SqlConnectionStringBuilder(connStr)
            {
                Pooling = true,
                MinPoolSize = 1,
                MaxPoolSize = 4,
            }.ConnectionString;

            var opts = new DbContextOptionsBuilder<StressDbContext>().UseSqlServer(pooledCs).Options;
            try
            {
                await using (var init = new StressDbContext(opts))
                {
                    await init.Database.EnsureCreatedAsync();
                }

                // Session 1 on pool: create a #temp table, change SET options, insert via EF Core
                await using (var conn1 = new SqlConnection(pooledCs))
                {
                    await conn1.OpenAsync();
                    await conn1.ExecuteAsync("CREATE TABLE #PoolLeak (X INT); INSERT INTO #PoolLeak VALUES (1); SET NOCOUNT ON;");
                }

                // Session 2 reuses pooled connection (triggers sp_reset_connection!):
                // #PoolLeak MUST be gone and SET NOCOUNT must be reset to OFF!
                bool tempCleaned;
                int affected;
                await using (var conn2 = new SqlConnection(pooledCs))
                {
                    await conn2.OpenAsync();
                    tempCleaned = (await conn2.ExecuteScalarAsync<int>("SELECT CASE WHEN OBJECT_ID(N'tempdb..#PoolLeak') IS NULL THEN 1 ELSE 0 END")) == 1;
                    affected = await conn2.ExecuteAsync("INSERT INTO dbo.Counters (Name, Value) VALUES (N'p1', 10), (N'p2', 20)");
                }

                // Reuse pooled connections across 5 sequential EF Core DbContexts
                for (int i = 1; i <= 5; i++)
                {
                    await using var ctx = new StressDbContext(opts);
                    var row = await ctx.Counters.SingleAsync(c => c.Name == "p1");
                    row.Value += 1;
                    await ctx.SaveChangesAsync();
                }

                await using var check = new StressDbContext(opts);
                var p1Val = await check.Counters.Where(c => c.Name == "p1").Select(c => c.Value).SingleAsync();
                return new { tempCleaned, affected, p1Val };
            }
            finally
            {
                SqlConnection.ClearAllPools();
            }
        }, log);

        Assert.True(result.tempCleaned);
        Assert.Equal(2, result.affected);
        Assert.Equal(15, result.p1Val);
    }

    public sealed class ContractVersionRow
    {
        public string Title { get; set; } = "";
        public string Status { get; set; } = "";
    }

    public sealed class EventRow
    {
        public string Kind { get; set; } = "";
        public int Score { get; set; }
    }
}
