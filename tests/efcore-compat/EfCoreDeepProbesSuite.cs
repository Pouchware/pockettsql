using Microsoft.Data.SqlClient;
using Microsoft.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore.Infrastructure;
using Microsoft.EntityFrameworkCore.Migrations;
using Xunit;
using Xunit.Abstractions;

namespace EfCoreCompat;

// ============================================================================
// Deep Probe 1: Primitive Collections (aggregates, ElementAt, nullable, DateOnly/Guid/decimal),
// Nested ToJson (nullable JSON, OwnsMany inside OwnsOne, SelectMany over JSON),
// String Trim(char), DateOnly/TimeOnly functions, Math, Nullable Contains
// ============================================================================
public sealed class DeepProbeDbContext(DbContextOptions<DeepProbeDbContext> options) : DbContext(options)
{
    public DbSet<RichItem> RichItems => Set<RichItem>();
    public DbSet<OrgUnit> OrgUnits => Set<OrgUnit>();
    public DbSet<StaffMember> StaffMembers => Set<StaffMember>();

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.Entity<RichItem>(b =>
        {
            b.ToTable("RichItems", tb => tb.HasComment("Catalog items with rich JSON and primitive collections"));
            b.HasKey(x => x.Id);
            b.Property(x => x.Code).HasMaxLength(60).IsRequired().HasComment("Unique padded item code");
            b.Property(x => x.Amount).HasPrecision(18, 4);
            b.Property(x => x.CreatedAt).HasDefaultValueSql("SYSUTCDATETIME()");
            b.PrimitiveCollection(x => x.Tags);
            b.PrimitiveCollection(x => x.Scores);
            b.PrimitiveCollection(x => x.Milestones);
            b.PrimitiveCollection(x => x.NullableNums);
            b.OwnsOne(x => x.OptionalEnvelope, eb =>
            {
                eb.ToJson();
                eb.OwnsMany(e => e.Lines);
            });
        });

        // Two-step / circular nullable FK (OrgUnit.LeadId <-> StaffMember.OrgUnitId)
        modelBuilder.Entity<OrgUnit>(b =>
        {
            b.ToTable("OrgUnits");
            b.HasKey(x => x.Id);
            b.Property(x => x.Name).HasMaxLength(80).IsRequired();
            b.HasOne(x => x.Lead)
                .WithMany()
                .HasForeignKey(x => x.LeadId)
                .OnDelete(DeleteBehavior.NoAction);
        });
        modelBuilder.Entity<StaffMember>(b =>
        {
            b.ToTable("StaffMembers");
            b.HasKey(x => x.Id);
            b.Property(x => x.Name).HasMaxLength(80).IsRequired();
            b.HasOne(x => x.OrgUnit)
                .WithMany(o => o.Members)
                .HasForeignKey(x => x.OrgUnitId)
                .OnDelete(DeleteBehavior.NoAction);
        });
    }
}

public sealed class JsonEnvelope
{
    public string Carrier { get; set; } = "";
    public List<JsonEnvelopeLine> Lines { get; set; } = [];
}

public sealed class JsonEnvelopeLine
{
    public string Sku { get; set; } = "";
    public int Qty { get; set; }
}

public sealed class RichItem
{
    public int Id { get; set; }
    public string Code { get; set; } = "";
    public int? BucketId { get; set; }
    public decimal Amount { get; set; }
    public DateOnly ReleaseDate { get; set; }
    public TimeOnly OpenTime { get; set; }
    public DateTime CreatedAt { get; set; }
    public List<string> Tags { get; set; } = [];
    public List<int> Scores { get; set; } = [];
    public List<DateOnly> Milestones { get; set; } = [];
    public List<int>? NullableNums { get; set; }
    public JsonEnvelope? OptionalEnvelope { get; set; }
}

public sealed class OrgUnit
{
    public int Id { get; set; }
    public string Name { get; set; } = "";
    public int? LeadId { get; set; }
    public StaffMember? Lead { get; set; }
    public List<StaffMember> Members { get; set; } = [];
}

public sealed class StaffMember
{
    public int Id { get; set; }
    public string Name { get; set; } = "";
    public int? OrgUnitId { get; set; }
    public OrgUnit? OrgUnit { get; set; }
}

// ============================================================================
// Deep Probe 2: Migrations with Extended Properties (HasComment),
// DropPrimaryKey/AddPrimaryKey, AlterSequence, ON UPDATE CASCADE / SET DEFAULT
// ============================================================================
public sealed class CommentMigDbContext(DbContextOptions<CommentMigDbContext> options) : DbContext(options);

[DbContext(typeof(CommentMigDbContext))]
[Migration("20260301000001_CommentsAndSeq")]
public sealed class CommentMig01 : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.CreateSequence<int>(name: "TicketSeq", startValue: 10L, incrementBy: 2);

        mb.CreateTable(
            name: "Parents",
            comment: "Parent table description",
            columns: t => new
            {
                Code = t.Column<string>(maxLength: 20, nullable: false, comment: "Parent key code"),
                Title = t.Column<string>(maxLength: 100, nullable: false),
            },
            constraints: t =>
            {
                t.PrimaryKey("PK_Parents", x => x.Code);
            });

        mb.CreateTable(
            name: "Children",
            columns: t => new
            {
                Id = t.Column<int>(nullable: false),
                ParentCode = t.Column<string>(maxLength: 20, nullable: false),
                Label = t.Column<string>(maxLength: 80, nullable: false),
            },
            constraints: t =>
            {
                t.PrimaryKey("PK_Children", x => x.Id);
                t.ForeignKey(
                    name: "FK_Children_Parents",
                    column: x => x.ParentCode,
                    principalTable: "Parents",
                    principalColumn: "Code",
                    onDelete: ReferentialAction.Cascade,
                    onUpdate: ReferentialAction.Cascade);
            });
    }

    protected override void Down(MigrationBuilder mb)
    {
        mb.DropTable("Children");
        mb.DropTable("Parents");
        mb.DropSequence("TicketSeq");
    }
}

[DbContext(typeof(CommentMigDbContext))]
[Migration("20260302000002_AlterCommentsSeqPk")]
public sealed class CommentMig02 : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.AlterSequence(name: "TicketSeq", incrementBy: 5);
        mb.RestartSequence(name: "TicketSeq", startValue: 500L);

        mb.AlterTable(name: "Parents", comment: "Updated parent description", oldComment: "Parent table description");
        mb.AlterColumn<string>(
            name: "Code",
            table: "Parents",
            maxLength: 20,
            nullable: false,
            comment: "Updated key code",
            oldClrType: typeof(string),
            oldMaxLength: 20,
            oldComment: "Parent key code");

        // Rebuild PK on Children (DropPrimaryKey + AddPrimaryKey composite)
        mb.DropPrimaryKey(name: "PK_Children", table: "Children");
        mb.AddPrimaryKey(name: "PK_Children_Composite", table: "Children", columns: ["ParentCode", "Id"]);
    }

    protected override void Down(MigrationBuilder mb)
    {
        mb.DropPrimaryKey(name: "PK_Children_Composite", table: "Children");
        mb.AddPrimaryKey(name: "PK_Children", table: "Children", column: "Id");
        mb.AlterColumn<string>(
            name: "Code",
            table: "Parents",
            maxLength: 20,
            nullable: false,
            comment: "Parent key code",
            oldClrType: typeof(string),
            oldMaxLength: 20,
            oldComment: "Updated key code");
        mb.AlterTable(name: "Parents", comment: "Parent table description", oldComment: "Updated parent description");
        mb.AlterSequence(name: "TicketSeq", incrementBy: 2);
    }
}

[Collection("OrmCompat")]
public sealed class EfCoreDeepProbesSuite(OrmServerFixture fx, ITestOutputHelper log)
{
    [Fact]
    public async Task DeepProbe_PrimitiveCollectionAggregates_TrimChars_DateOnly_NullableContains_NestedJson()
    {
        var result = await fx.RunDualAsync("EfDeep1", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<DeepProbeDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new DeepProbeDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            ctx.RichItems.AddRange(
                new RichItem
                {
                    Code = "__00123__",
                    BucketId = 10,
                    Amount = 12.3456m,
                    ReleaseDate = new DateOnly(2026, 3, 15),
                    OpenTime = new TimeOnly(9, 30, 0),
                    Tags = ["rust", "runtime", "db"],
                    Scores = [10, 20, 30, 40],
                    Milestones = [new DateOnly(2026, 1, 1), new DateOnly(2026, 6, 1)],
                    NullableNums = [1, 2, 3],
                    OptionalEnvelope = new JsonEnvelope
                    {
                        Carrier = "DHL",
                        Lines =
                        [
                            new JsonEnvelopeLine { Sku = "A1", Qty = 3 },
                            new JsonEnvelopeLine { Sku = "B2", Qty = 7 },
                        ]
                    }
                },
                new RichItem
                {
                    Code = "00456///",
                    BucketId = null,
                    Amount = -45.6789m,
                    ReleaseDate = new DateOnly(2026, 7, 20),
                    OpenTime = new TimeOnly(14, 15, 0),
                    Tags = ["dotnet", "efcore"],
                    Scores = [5, 15],
                    Milestones = [new DateOnly(2026, 12, 31)],
                    NullableNums = null,
                    OptionalEnvelope = null
                },
                new RichItem
                {
                    Code = "100%_test[a]",
                    BucketId = 20,
                    Amount = 99.5000m,
                    ReleaseDate = new DateOnly(2025, 11, 5),
                    OpenTime = new TimeOnly(22, 0, 0),
                    Tags = ["sql"],
                    Scores = [100],
                    Milestones = [],
                    NullableNums = [],
                    OptionalEnvelope = new JsonEnvelope
                    {
                        Carrier = "UPS",
                        Lines = []
                    }
                });
            await ctx.SaveChangesAsync();

            await using var r = new DeepProbeDbContext(opts);

            // 1. Primitive collection aggregates & predicates over OPENJSON
            var primAggs = await r.RichItems
                .OrderBy(x => x.Id)
                .Select(x => new
                {
                    x.Code,
                    ScoreSum = x.Scores.Sum(),
                    ScoreMax = x.Scores.Max(),
                    ScoreCount = x.Scores.Count,
                    HasRuTag = x.Tags.Any(t => t.StartsWith("ru")),
                    HasNullNums = x.NullableNums == null,
                    NullNumsCount = x.NullableNums != null ? x.NullableNums.Count : -1,
                })
                .ToListAsync();

            // 2. Parameterized ElementAt on primitive collection
            int idx = 1;
            var secondTag = await r.RichItems
                .Where(x => x.Tags.Count > idx)
                .OrderBy(x => x.Id)
                .Select(x => new { x.Code, SecondTag = x.Tags[idx] })
                .ToListAsync();

            // 3. DateOnly primitive collection Contains
            var targetDate = new DateOnly(2026, 6, 1);
            var withMilestone = await r.RichItems
                .Where(x => x.Milestones.Contains(targetDate))
                .Select(x => x.Code)
                .ToListAsync();

            // 4. Trim(char), TrimStart(char), TrimEnd(char) (SQL Server 2022 2-arg LTRIM/RTRIM & TRIM(chars FROM ...))
            var trimmed = await r.RichItems
                .OrderBy(x => x.Id)
                .Select(x => new
                {
                    TrimUnder = x.Code.Trim('_'),
                    TrimStartZero = x.Code.TrimStart('0'),
                    TrimEndSlash = x.Code.TrimEnd('/'),
                    AbsAmt = Math.Abs(x.Amount),
                    FloorAmt = Math.Floor(x.Amount),
                    CeilAmt = Math.Ceiling(x.Amount),
                    Round2 = Math.Round(x.Amount, 2),
                    ReleasePlus5 = x.ReleaseDate.AddDays(5).ToString(),
                    ReleaseMonth = x.ReleaseDate.Month,
                    OpenHour = x.OpenTime.Hour,
                })
                .ToListAsync();

            // 5. String.Contains with LIKE metacharacters (% _ [)
            var specialPattern = "%_test[";
            var specialMatched = await r.RichItems
                .Where(x => x.Code.Contains(specialPattern))
                .Select(x => x.Code)
                .ToListAsync();

            // 6. Nullable list Contains with NULL element
            var bucketFilter = new List<int?> { 10, null };
            var byNullableBucket = await r.RichItems
                .Where(x => bucketFilter.Contains(x.BucketId))
                .OrderBy(x => x.Id)
                .Select(x => x.Code)
                .ToListAsync();

            // 7. Nested OwnsMany inside OwnsOne.ToJson + NULL envelope filtering + SelectMany over JSON
            var nullEnvCodes = await r.RichItems
                .Where(x => x.OptionalEnvelope == null)
                .Select(x => x.Code)
                .ToListAsync();

            var envSummary = await r.RichItems
                .Where(x => x.OptionalEnvelope != null)
                .OrderBy(x => x.Id)
                .Select(x => new
                {
                    x.Code,
                    Carrier = x.OptionalEnvelope!.Carrier,
                    LineCount = x.OptionalEnvelope!.Lines.Count,
                    TotalQty = x.OptionalEnvelope!.Lines.Sum(l => l.Qty),
                })
                .ToListAsync();

            var flattenedLines = await r.RichItems
                .Where(x => x.OptionalEnvelope != null)
                .SelectMany(x => x.OptionalEnvelope!.Lines)
                .OrderBy(l => l.Sku)
                .Select(l => $"{l.Sku}:{l.Qty}")
                .ToListAsync();

            // 8. Two-step circular FK insert + update in EF Core
            var unit = new OrgUnit { Name = "Core" };
            var lead = new StaffMember { Name = "Ada", OrgUnit = unit };
            ctx.OrgUnits.Add(unit);
            ctx.StaffMembers.Add(lead);
            await ctx.SaveChangesAsync();
            unit.Lead = lead;
            await ctx.SaveChangesAsync();

            var loadedLead = await r.OrgUnits.Include(u => u.Lead).SingleAsync();

            return new
            {
                primAggs,
                secondTag,
                withMilestone,
                trimmed,
                specialMatched,
                byNullableBucket,
                nullEnvCodes,
                envSummary,
                flattenedLines,
                leadName = loadedLead.Lead!.Name,
            };
        }, log);

        Assert.Equal(3, result.primAggs.Count);
        Assert.Equal(["100%_test[a]"], result.specialMatched);
        Assert.Equal(2, result.byNullableBucket.Count);
        Assert.Equal(["A1:3", "B2:7"], result.flattenedLines);
        Assert.Equal("Ada", result.leadName);
    }

    [Fact]
    public async Task DeepProbe_Migrations_ExtendedPropertiesComments_AlterSequence_RebuildPk_OnUpdateCascade()
    {
        var result = await fx.RunDualAsync("EfDeepMig", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<CommentMigDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new CommentMigDbContext(opts);
            var migrator = ctx.GetService<IMigrator>();

            async Task<int> NextSeqAsync()
            {
                var list = await ctx.Database.SqlQueryRaw<int>("SELECT NEXT VALUE FOR [dbo].[TicketSeq] AS [Value]").ToListAsync();
                return list.Single();
            }

            // Apply migration 1
            await migrator.MigrateAsync("20260301000001_CommentsAndSeq");
            var seq1 = await NextSeqAsync();

            await ctx.Database.ExecuteSqlRawAsync("""
                INSERT INTO [dbo].[Parents] ([Code], [Title]) VALUES (N'P1', N'Parent One');
                INSERT INTO [dbo].[Children] ([Id], [ParentCode], [Label]) VALUES (1, N'P1', N'Child One');
                """);

            // Test ON UPDATE CASCADE on Parent PK change
            await ctx.Database.ExecuteSqlRawAsync("UPDATE [dbo].[Parents] SET [Code] = N'P1-NEW' WHERE [Code] = N'P1';");
            var childParentAfterCascade = await ctx.Database
                .SqlQueryRaw<string>("SELECT [ParentCode] AS [Value] FROM [dbo].[Children] WHERE [Id] = 1")
                .SingleAsync();

            // Apply migration 2 (AlterSequence, RestartSequence, AlterTable/AlterColumn comments, DropPrimaryKey + AddPrimaryKey)
            await ctx.Database.MigrateAsync();
            var seq2 = await NextSeqAsync();
            var seq3 = await NextSeqAsync();

            // Composite PK now allows same Id under a different ParentCode
            await ctx.Database.ExecuteSqlRawAsync("""
                INSERT INTO [dbo].[Parents] ([Code], [Title]) VALUES (N'P2', N'Parent Two');
                INSERT INTO [dbo].[Children] ([Id], [ParentCode], [Label]) VALUES (1, N'P2', N'Child One Under P2');
                """);
            var childCount = await ctx.Database.SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM [dbo].[Children]").SingleAsync();

            // Verify extended property comment updated
            var tableComment = await ctx.Database.SqlQueryRaw<string>(
                """
                SELECT CAST(ep.[value] AS NVARCHAR(200)) AS [Value]
                FROM sys.extended_properties ep
                WHERE ep.major_id = OBJECT_ID(N'dbo.Parents') AND ep.minor_id = 0 AND ep.name = N'MS_Description'
                """).SingleAsync();

            return new { seq1, childParentAfterCascade, seq2, seq3, childCount, tableComment };
        }, log);

        Assert.Equal(10, result.seq1);
        Assert.Equal("P1-NEW", result.childParentAfterCascade);
        Assert.Equal(500, result.seq2);
        Assert.Equal(505, result.seq3);
        Assert.Equal(2, result.childCount);
        Assert.Equal("Updated parent description", result.tableComment);
    }

    [Fact]
    public async Task DeepProbe_EnsureDeleted_And_SplitQueryWithPagination()
    {
        var result = await fx.RunDualAsync("EfDelSplit", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<DeepProbeDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new DeepProbeDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            // Seed 5 OrgUnits with 3 members each
            for (int i = 1; i <= 5; i++)
            {
                var u = new OrgUnit { Name = $"Unit-{i:D2}" };
                for (int j = 1; j <= 3; j++)
                {
                    u.Members.Add(new StaffMember { Name = $"Staff-{i:D2}-{j:D2}" });
                }
                ctx.OrgUnits.Add(u);
            }
            await ctx.SaveChangesAsync();

            // AsSplitQuery + OrderBy + Skip + Take + Include (generates OFFSET/FETCH inside JOIN subquery!)
            await using var r = new DeepProbeDbContext(opts);
            var pagedUnits = await r.OrgUnits
                .Include(u => u.Members.OrderBy(m => m.Name))
                .OrderBy(u => u.Name)
                .Skip(1)
                .Take(2)
                .AsSplitQuery()
                .AsNoTracking()
                .ToListAsync();

            var pagedShape = pagedUnits.Select(u => new
            {
                u.Name,
                Members = u.Members.Select(m => m.Name).ToList(),
            }).ToList();

            // EnsureDeletedAsync on existing DB, then EnsureCreatedAsync again
            await r.DisposeAsync();
            await ctx.DisposeAsync();

            await using var lifecycleCtx = new DeepProbeDbContext(opts);
            var deleted1 = await lifecycleCtx.Database.EnsureDeletedAsync();
            var deleted2 = await lifecycleCtx.Database.EnsureDeletedAsync();
            var recreated = await lifecycleCtx.Database.EnsureCreatedAsync();

            return new { pagedShape, deleted1, deleted2, recreated };
        }, log);

        Assert.Equal(2, result.pagedShape.Count);
        Assert.Equal("Unit-02", result.pagedShape[0].Name);
        Assert.Equal(3, result.pagedShape[0].Members.Count);
        Assert.True(result.deleted1);
        Assert.False(result.deleted2);
        Assert.True(result.recreated);
    }
}
