using System.Data;
using Dapper;
using Microsoft.Data.SqlClient;
using Microsoft.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore.Infrastructure;
using Microsoft.EntityFrameworkCore.Migrations;
using Xunit;
using Xunit.Abstractions;

namespace EfCoreCompat;

// ============================================================================
// Advanced EF Core 10 Model: Primitive Collections, Triggers, HiLo, Views,
// DbFunctions (Scalar UDF + TVF), Self-Referencing, Collation, Large Payloads
// ============================================================================
public sealed class AdvancedOrmDbContext(DbContextOptions<AdvancedOrmDbContext> options) : DbContext(options)
{
    public DbSet<ProductDoc> ProductDocs => Set<ProductDoc>();
    public DbSet<TriggeredOrder> TriggeredOrders => Set<TriggeredOrder>();
    public DbSet<TriggerAudit> TriggerAudits => Set<TriggerAudit>();
    public DbSet<HiLoItem> HiLoItems => Set<HiLoItem>();
    public DbSet<CategoryNode> CategoryNodes => Set<CategoryNode>();
    public DbSet<ProductSummaryView> ProductSummaryViews => Set<ProductSummaryView>();

    public static decimal ComputeDiscountedPrice(decimal price, int pct) => throw new NotSupportedException();

    public IQueryable<ProductSummaryView> GetCategoriesAbovePrice(decimal minPrice) =>
        FromExpression(() => GetCategoriesAbovePrice(minPrice));

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.HasSequence<int>("HiLoSeq").StartsAt(100).IncrementsBy(10);

        modelBuilder.Entity<ProductDoc>(b =>
        {
            b.ToTable("ProductDocs");
            b.HasKey(x => x.Id);
            b.Property(x => x.Sku).HasMaxLength(40).IsRequired();
            b.Property(x => x.Name).HasMaxLength(120).IsRequired();
            b.Property(x => x.Category).HasMaxLength(60).IsRequired();
            b.Property(x => x.Price).HasPrecision(18, 2);
            b.Property(x => x.SeqGuid).HasDefaultValueSql("NEWSEQUENTIALID()");
            // Primitive collections (EF Core 8/9/10 JSON-backed arrays/lists!)
            b.PrimitiveCollection(x => x.Tags);
            b.PrimitiveCollection(x => x.Scores);
            b.ComplexProperty(x => x.Meta, cb => cb.ToJson());
        });

        modelBuilder.Entity<TriggeredOrder>(b =>
        {
            b.ToTable("TriggeredOrders", tb => tb.HasTrigger("TR_TriggeredOrders_Audit"));
            b.HasKey(x => x.Id);
            b.Property(x => x.OrderNo).HasMaxLength(40).IsRequired();
            b.Property(x => x.Amount).HasPrecision(18, 2);
            b.Property(x => x.RowVersion).IsRowVersion();
        });

        modelBuilder.Entity<TriggerAudit>(b =>
        {
            b.ToTable("TriggerAudits");
            b.HasKey(x => x.Id);
            b.Property(x => x.Action).HasMaxLength(20).IsRequired();
            b.Property(x => x.OrderNo).HasMaxLength(40).IsRequired();
        });

        modelBuilder.Entity<HiLoItem>(b =>
        {
            b.ToTable("HiLoItems");
            b.HasKey(x => x.Id);
            b.Property(x => x.Id).UseHiLo("HiLoSeq");
            b.Property(x => x.Label).HasMaxLength(80).IsRequired();
        });

        modelBuilder.Entity<CategoryNode>(b =>
        {
            b.ToTable("CategoryNodes");
            b.HasKey(x => x.Id);
            b.Property(x => x.Name).HasMaxLength(80).IsRequired();
            b.HasOne(x => x.Parent)
                .WithMany(x => x.Children)
                .HasForeignKey(x => x.ParentId)
                .OnDelete(DeleteBehavior.Restrict);
        });

        modelBuilder.Entity<ProductSummaryView>(b =>
        {
            b.HasNoKey();
            b.ToView("vw_ProductCategorySummary");
            b.Property(x => x.AvgPrice).HasPrecision(18, 2);
        });

        modelBuilder.HasDbFunction(typeof(AdvancedOrmDbContext).GetMethod(nameof(ComputeDiscountedPrice))!)
            .HasName("fn_ComputeDiscounted")
            .HasSchema("dbo");

        modelBuilder.HasDbFunction(typeof(AdvancedOrmDbContext).GetMethod(nameof(GetCategoriesAbovePrice))!)
            .HasName("tvf_CategoriesAbovePrice")
            .HasSchema("dbo");
    }
}

public sealed class DocMeta
{
    public string Author { get; set; } = "";
    public int Revision { get; set; }
}

public sealed class ProductDoc
{
    public int Id { get; set; }
    public Guid SeqGuid { get; set; }
    public string Sku { get; set; } = "";
    public string Name { get; set; } = "";
    public string Category { get; set; } = "";
    public decimal Price { get; set; }
    public TimeSpan Warranty { get; set; }
    public string LargeText { get; set; } = "";
    public byte[] LargeBlob { get; set; } = [];
    public List<string> Tags { get; set; } = [];
    public List<int> Scores { get; set; } = [];
    public DocMeta Meta { get; set; } = new();
}

public sealed class TriggeredOrder
{
    public int Id { get; set; }
    public string OrderNo { get; set; } = "";
    public decimal Amount { get; set; }
    public byte[] RowVersion { get; set; } = [];
}

public sealed class TriggerAudit
{
    public int Id { get; set; }
    public string Action { get; set; } = "";
    public string OrderNo { get; set; } = "";
}

public sealed class HiLoItem
{
    public int Id { get; set; }
    public string Label { get; set; } = "";
}

public sealed class CategoryNode
{
    public int Id { get; set; }
    public int? ParentId { get; set; }
    public string Name { get; set; } = "";
    public CategoryNode? Parent { get; set; }
    public List<CategoryNode> Children { get; set; } = [];
}

public sealed class ProductSummaryView
{
    public string Category { get; set; } = "";
    public int ItemCount { get; set; }
    public decimal AvgPrice { get; set; }
}

// ============================================================================
// Migration Edge Cases DbContext (RenameIndex, DropCheck, DropUnique,
// AlterColumn NULL->NOT NULL, int->bigint, nvarchar(50)->nvarchar(max))
// ============================================================================
public sealed class EdgeMigDbContext(DbContextOptions<EdgeMigDbContext> options) : DbContext(options);

[DbContext(typeof(EdgeMigDbContext))]
[Migration("20260201000001_Base")]
public sealed class EdgeMig01_Base : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.CreateTable(
            name: "Widgets",
            columns: t => new
            {
                Id = t.Column<int>(nullable: false).Annotation("SqlServer:Identity", "1, 1"),
                Code = t.Column<string>(maxLength: 50, nullable: false),
                Weight = t.Column<int>(nullable: true),
                Note = t.Column<string>(maxLength: 50, nullable: true),
            },
            constraints: t =>
            {
                t.PrimaryKey("PK_Widgets", x => x.Id);
                t.UniqueConstraint("AK_Widgets_Code", x => x.Code);
                t.CheckConstraint("CK_Widgets_Weight", "[Weight] IS NULL OR [Weight] > 0");
            });

        mb.CreateIndex(name: "IX_Widgets_Note_Old", table: "Widgets", column: "Code");
        mb.CreateIndex(name: "IX_Widgets_Weight", table: "Widgets", column: "Weight");
    }

    protected override void Down(MigrationBuilder mb)
    {
        mb.DropTable(name: "Widgets");
    }
}

[DbContext(typeof(EdgeMigDbContext))]
[Migration("20260202000002_AlterEdges")]
public sealed class EdgeMig02_AlterEdges : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.Sql("UPDATE [dbo].[Widgets] SET [Weight] = 10 WHERE [Weight] IS NULL;");

        mb.DropCheckConstraint(name: "CK_Widgets_Weight", table: "Widgets");
        mb.DropUniqueConstraint(name: "AK_Widgets_Code", table: "Widgets");
        mb.DropIndex(name: "IX_Widgets_Weight", table: "Widgets");
        mb.RenameIndex(name: "IX_Widgets_Note_Old", table: "Widgets", newName: "IX_Widgets_Note_New");

        mb.AlterColumn<long>(
            name: "Weight",
            table: "Widgets",
            type: "bigint",
            nullable: false,
            defaultValue: 1L,
            oldClrType: typeof(int),
            oldType: "int",
            oldNullable: true);

        mb.AlterColumn<string>(
            name: "Note",
            table: "Widgets",
            type: "nvarchar(max)",
            nullable: true,
            oldClrType: typeof(string),
            oldType: "nvarchar(50)",
            oldMaxLength: 50,
            oldNullable: true);

        mb.AddCheckConstraint(name: "CK_Widgets_Weight_Pos", table: "Widgets", sql: "[Weight] >= 1");
        mb.AddUniqueConstraint(name: "AK_Widgets_Code_V2", table: "Widgets", column: "Code");
        mb.CreateIndex(name: "IX_Widgets_Weight", table: "Widgets", column: "Weight");
    }

    protected override void Down(MigrationBuilder mb)
    {
        mb.DropIndex(name: "IX_Widgets_Weight", table: "Widgets");
        mb.DropUniqueConstraint(name: "AK_Widgets_Code_V2", table: "Widgets");
        mb.DropCheckConstraint(name: "CK_Widgets_Weight_Pos", table: "Widgets");
        mb.AlterColumn<string>(
            name: "Note",
            table: "Widgets",
            type: "nvarchar(50)",
            maxLength: 50,
            nullable: true,
            oldClrType: typeof(string),
            oldType: "nvarchar(max)",
            oldNullable: true);
        mb.AlterColumn<int>(
            name: "Weight",
            table: "Widgets",
            type: "int",
            nullable: true,
            oldClrType: typeof(long),
            oldType: "bigint",
            oldNullable: false,
            oldDefaultValue: 1L);
        mb.RenameIndex(name: "IX_Widgets_Note_New", table: "Widgets", newName: "IX_Widgets_Note_Old");
        mb.CreateIndex(name: "IX_Widgets_Weight", table: "Widgets", column: "Weight");
        mb.AddUniqueConstraint(name: "AK_Widgets_Code", table: "Widgets", column: "Code");
        mb.AddCheckConstraint(name: "CK_Widgets_Weight", table: "Widgets", sql: "[Weight] IS NULL OR [Weight] > 0");
    }
}

[Collection("OrmCompat")]
public sealed class EfCoreAdvancedSuite(OrmServerFixture fx, ITestOutputHelper log)
{
    [Fact]
    public async Task EfCore10_Triggers_OutputIntoTableVar_BatchedInsertUpdateDelete()
    {
        var result = await fx.RunDualAsync("EfTrig", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<AdvancedOrmDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new AdvancedOrmDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            await ctx.Database.ExecuteSqlRawAsync("""
                CREATE TRIGGER dbo.TR_TriggeredOrders_Audit ON dbo.TriggeredOrders
                AFTER INSERT, UPDATE, DELETE
                AS
                BEGIN
                    SET NOCOUNT ON;
                    INSERT INTO dbo.TriggerAudits (Action, OrderNo)
                    SELECT N'INS', i.OrderNo FROM inserted i
                    WHERE NOT EXISTS (SELECT 1 FROM deleted d WHERE d.Id = i.Id);

                    INSERT INTO dbo.TriggerAudits (Action, OrderNo)
                    SELECT N'UPD', i.OrderNo FROM inserted i
                    INNER JOIN deleted d ON d.Id = i.Id;

                    INSERT INTO dbo.TriggerAudits (Action, OrderNo)
                    SELECT N'DEL', d.OrderNo FROM deleted d
                    WHERE NOT EXISTS (SELECT 1 FROM inserted i WHERE i.Id = d.Id);
                END
                """);

            // Multi-row insert on triggered table -> EF Core uses OUTPUT INSERTED.* INTO @inserted0!
            var orders = Enumerable.Range(1, 6)
                .Select(i => new TriggeredOrder { OrderNo = $"ORD-{i:D2}", Amount = i * 10.50m })
                .ToList();
            ctx.TriggeredOrders.AddRange(orders);
            await ctx.SaveChangesAsync();

            var insertedIds = orders.Select(o => o.Id).ToList();
            var allRv8 = orders.All(o => o.RowVersion.Length == 8);

            // Update + Delete on triggered table
            orders[0].Amount = 999.00m;
            orders[1].Amount = 888.00m;
            ctx.TriggeredOrders.Remove(orders[5]);
            await ctx.SaveChangesAsync();

            var audits = await ctx.TriggerAudits
                .OrderBy(a => a.Action)
                .ThenBy(a => a.OrderNo)
                .Select(a => $"{a.Action}:{a.OrderNo}")
                .ToListAsync();

            var remaining = await ctx.TriggeredOrders
                .OrderBy(o => o.OrderNo)
                .Select(o => new { o.OrderNo, o.Amount })
                .ToListAsync();

            return new { insertedIds, allRv8, audits, remaining };
        }, log);

        Assert.Equal(6, result.insertedIds.Count);
        Assert.True(result.allRv8);
        Assert.Equal(9, result.audits.Count); // 6 INS + 2 UPD + 1 DEL
        Assert.Equal(5, result.remaining.Count);
    }

    [Fact]
    public async Task EfCore10_PrimitiveCollections_OpenJson_And_ExecuteUpdateJson_And_TopN()
    {
        var result = await fx.RunDualAsync("EfPrimJson", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<AdvancedOrmDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new AdvancedOrmDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            ctx.ProductDocs.AddRange(
                new ProductDoc
                {
                    Sku = "P1", Name = "Alpha", Category = "Books", Price = 25.00m,
                    Warranty = TimeSpan.FromHours(12),
                    Tags = ["sql", "rust", "fast"], Scores = [10, 42, 99],
                    Meta = new DocMeta { Author = "Ada", Revision = 1 }
                },
                new ProductDoc
                {
                    Sku = "P2", Name = "Beta", Category = "Books", Price = 55.00m,
                    Warranty = TimeSpan.FromHours(23),
                    Tags = ["dotnet", "efcore"], Scores = [5, 15],
                    Meta = new DocMeta { Author = "Grace", Revision = 2 }
                },
                new ProductDoc
                {
                    Sku = "P3", Name = "Gamma", Category = "Hardware", Price = 120.00m,
                    Warranty = TimeSpan.FromMinutes(90),
                    Tags = ["rust", "nvme"], Scores = [42, 88, 100],
                    Meta = new DocMeta { Author = "Alan", Revision = 1 }
                },
                new ProductDoc
                {
                    Sku = "P4", Name = "Delta", Category = "Hardware", Price = 80.00m,
                    Warranty = TimeSpan.FromSeconds(3600),
                    Tags = ["gpu"], Scores = [7],
                    Meta = new DocMeta { Author = "Ada", Revision = 3 }
                });
            await ctx.SaveChangesAsync();

            // Primitive collection queries -> OPENJSON([col]), JSON_VALUE([col], '$[0]')
            var hasRust = await ctx.ProductDocs
                .Where(p => p.Tags.Contains("rust"))
                .OrderBy(p => p.Sku)
                .Select(p => new { p.Sku, FirstTag = p.Tags[0], TagCount = p.Tags.Count })
                .ToListAsync();

            var hasScore42 = await ctx.ProductDocs
                .Where(p => p.Scores.Contains(42))
                .OrderBy(p => p.Sku)
                .Select(p => p.Sku)
                .ToListAsync();

            // GroupBy -> Top-1 per group (translates to ROW_NUMBER() OVER (PARTITION BY ... ORDER BY ...))
            var topPerCategoryRaw = await ctx.ProductDocs
                .GroupBy(p => p.Category)
                .Select(g => g.OrderByDescending(x => x.Price).Select(x => new { x.Category, x.Sku, x.Price }).First())
                .ToListAsync();
            var topPerCategory = topPerCategoryRaw.OrderBy(x => x.Category).ToList();

            // ExecuteUpdate with OrderBy().Take(2) -> CTE UPDATE TOP / ROW_NUMBER
            var updatedTop2 = await ctx.ProductDocs
                .OrderBy(p => p.Price)
                .Take(2)
                .ExecuteUpdateAsync(s => s.SetProperty(p => p.Price, p => p.Price + 5.00m));

            // ExecuteUpdate on JSON property (EF Core 10 JSON_MODIFY)
            var updatedJson = await ctx.ProductDocs
                .Where(p => p.Sku == "P1")
                .ExecuteUpdateAsync(s => s
                    .SetProperty(p => p.Meta.Author, "Ada Lovelace")
                    .SetProperty(p => p.Meta.Revision, p => p.Meta.Revision + 1));

            // ExecuteDelete with OrderBy().Take(1)
            var deletedLowest = await ctx.ProductDocs
                .OrderBy(p => p.Price)
                .Take(1)
                .ExecuteDeleteAsync();

            await using var readCtx = new AdvancedOrmDbContext(opts);
            var after = await readCtx.ProductDocs
                .OrderBy(p => p.Sku)
                .Select(p => new { p.Sku, p.Price, p.Meta.Author, p.Meta.Revision })
                .ToListAsync();

            return new { hasRust, hasScore42, topPerCategory, updatedTop2, updatedJson, deletedLowest, after };
        }, log);

        Assert.Equal(2, result.hasRust.Count);
        Assert.Equal(["P1", "P3"], result.hasScore42);
        Assert.Equal(2, result.topPerCategory.Count);
        Assert.Equal(2, result.updatedTop2);
        Assert.Equal(1, result.updatedJson);
        Assert.Equal(1, result.deletedLowest);
        Assert.Equal(3, result.after.Count);
    }

    [Fact]
    public async Task EfCore10_HiLo_Views_DbFunctions_RightJoin_Collation_SelfRef_LargePayloads_BigBatch()
    {
        var result = await fx.RunDualAsync("EfAdvMisc", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<AdvancedOrmDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new AdvancedOrmDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            // Create View, Scalar UDF, Inline TVF, Stored Proc
            await ctx.Database.ExecuteSqlRawAsync("""
                CREATE VIEW dbo.vw_ProductCategorySummary AS
                SELECT Category, COUNT(*) AS ItemCount, CAST(AVG(Price) AS DECIMAL(18,2)) AS AvgPrice
                FROM dbo.ProductDocs
                GROUP BY Category;
                """);
            await ctx.Database.ExecuteSqlRawAsync("""
                CREATE FUNCTION dbo.fn_ComputeDiscounted(@price DECIMAL(18,2), @pct INT)
                RETURNS DECIMAL(18,2)
                AS
                BEGIN
                    RETURN CAST(@price * (100 - @pct) / 100.0 AS DECIMAL(18,2));
                END
                """);
            await ctx.Database.ExecuteSqlRawAsync("""
                CREATE FUNCTION dbo.tvf_CategoriesAbovePrice(@minPrice DECIMAL(18,2))
                RETURNS TABLE
                AS
                RETURN (
                    SELECT Category, COUNT(*) AS ItemCount, CAST(AVG(Price) AS DECIMAL(18,2)) AS AvgPrice
                    FROM dbo.ProductDocs
                    WHERE Price >= @minPrice
                    GROUP BY Category
                );
                """);
            await ctx.Database.ExecuteSqlRawAsync("""
                CREATE PROCEDURE dbo.usp_FindHiLoByPrefix @Prefix NVARCHAR(20)
                AS
                BEGIN
                    SET NOCOUNT ON;
                    SELECT Id, Label FROM dbo.HiLoItems WHERE Label LIKE @Prefix ORDER BY Id;
                END
                """);

            // 1. HiLo sequence key generation (insert 12 items -> crosses 10-item HiLo block!)
            var hiloItems = Enumerable.Range(1, 12).Select(i => new HiLoItem { Label = $"H-{i:D2}" }).ToList();
            ctx.HiLoItems.AddRange(hiloItems);
            await ctx.SaveChangesAsync();

            // 2. Large 80KB NVARCHAR(MAX) with emoji surrogate pairs + 80KB VARBINARY(MAX) + 50-row batch MERGE
            var bigText = string.Concat(Enumerable.Repeat("İstanbul🚀日本語—", 4000)); // ~60KB UTF-16
            var bigBlob = new byte[65536];
            for (int i = 0; i < bigBlob.Length; i++) bigBlob[i] = (byte)((i * 31 + 7) & 0xFF);

            var docs = Enumerable.Range(1, 50).Select(i => new ProductDoc
            {
                Sku = $"SKU-{i:D3}",
                Name = i == 1 ? "istanbul" : i == 2 ? "İSTANBUL" : $"Item {i}",
                Category = i % 2 == 0 ? "Even" : "Odd",
                Price = 10.00m + i * 2.50m,
                Warranty = TimeSpan.FromMinutes(i * 15),
                LargeText = i == 1 ? bigText : $"short-{i}",
                LargeBlob = i == 1 ? bigBlob : [(byte)i, 0x00, 0xFF],
                Tags = [$"t{i}"],
                Scores = [i],
                Meta = new DocMeta { Author = "Batch", Revision = i }
            }).ToList();
            ctx.ProductDocs.AddRange(docs);
            await ctx.SaveChangesAsync();

            // 3. Self-referencing hierarchy
            var root = new CategoryNode { Name = "Root" };
            var childA = new CategoryNode { Name = "ChildA", Parent = root };
            var childB = new CategoryNode { Name = "ChildB", Parent = root };
            var grandA1 = new CategoryNode { Name = "GrandA1", Parent = childA };
            ctx.CategoryNodes.AddRange(root, childA, childB, grandA1);
            await ctx.SaveChangesAsync();

            await using var readCtx = new AdvancedOrmDbContext(opts);

            // Keyless View query
            var viewRows = await readCtx.ProductSummaryViews.OrderBy(v => v.Category).ToListAsync();

            // Scalar UDF via HasDbFunction
            var discounted = await readCtx.ProductDocs
                .Where(p => p.Sku == "SKU-004")
                .Select(p => AdvancedOrmDbContext.ComputeDiscountedPrice(p.Price, 20))
                .SingleAsync();

            // Inline TVF via FromExpression composed with LINQ
            var tvfRows = await readCtx.GetCategoriesAbovePrice(100.00m)
                .OrderBy(v => v.Category)
                .ToListAsync();

            // FromSql calling Stored Procedure
            var spCount = (await readCtx.HiLoItems
                .FromSqlInterpolated($"EXEC dbo.usp_FindHiLoByPrefix @Prefix = {"H-0%"}")
                .AsNoTracking()
                .ToListAsync()).Count;

            // EF.Functions.Collate (Turkish_CI_AS matches 'istanbul' == 'İSTANBUL'; Latin1_General_CS_AS distinguishes case)
            var turkishMatches = await readCtx.ProductDocs
                .Where(p => EF.Functions.Collate(p.Name, "Turkish_CI_AS") == "İSTANBUL")
                .OrderBy(p => p.Sku)
                .Select(p => p.Sku)
                .ToListAsync();

            var csMatches = await readCtx.ProductDocs
                .Where(p => EF.Functions.Collate(p.Name, "Latin1_General_CS_AS") == "istanbul")
                .Select(p => p.Sku)
                .ToListAsync();

            // EF Core 10 RightJoin
            var rightJoined = await readCtx.CategoryNodes
                .Where(c => c.ParentId != null)
                .RightJoin(
                    readCtx.CategoryNodes,
                    child => child.ParentId,
                    parent => (int?)parent.Id,
                    (child, parent) => new
                    {
                        Parent = parent.Name,
                        Child = child != null ? child.Name : "(leaf)"
                    })
                .OrderBy(x => x.Parent)
                .ThenBy(x => x.Child)
                .ToListAsync();

            // Verify large payloads & NEWSEQUENTIALID
            var doc1 = await readCtx.ProductDocs.SingleAsync(p => p.Sku == "SKU-001");
            var bigTextExact = doc1.LargeText == bigText;
            var bigBlobExact = doc1.LargeBlob.SequenceEqual(bigBlob);
            var seqGuidValid = doc1.SeqGuid != Guid.Empty;

            return new
            {
                hiloIds = hiloItems.Select(x => x.Id).ToList(),
                viewRows,
                discounted,
                tvfRows,
                spCount,
                turkishMatches,
                csMatches,
                rightJoined,
                bigTextExact,
                bigBlobExact,
                seqGuidValid,
            };
        }, log);

        Assert.Equal(12, result.hiloIds.Count);
        Assert.Equal(100, result.hiloIds[0]);
        Assert.Equal(111, result.hiloIds[11]);
        Assert.Equal(2, result.viewRows.Count);
        Assert.Equal(16.00m, result.discounted);
        Assert.Equal(9, result.spCount);
        Assert.Equal(["SKU-001", "SKU-002"], result.turkishMatches);
        Assert.Equal(["SKU-001"], result.csMatches);
        Assert.True(result.bigTextExact);
        Assert.True(result.bigBlobExact);
        Assert.True(result.seqGuidValid);
    }

    [Fact]
    public async Task EfCore10_MigrationEdges_RenameIndex_DropCheck_DropUnique_AlterNullabilityAndTypes()
    {
        var result = await fx.RunDualAsync("EfMigEdge", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<EdgeMigDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new EdgeMigDbContext(opts);
            var migrator = ctx.GetService<IMigrator>();

            await migrator.MigrateAsync("20260201000001_Base");
            await ctx.Database.ExecuteSqlRawAsync(
                "INSERT INTO [dbo].[Widgets] ([Code], [Weight], [Note]) VALUES (N'W1', NULL, N'initial'), (N'W2', 42, N'ok');");

            // Apply migration 2: fills NULL Weight, drops check/unique, renames index, widens int?->bigint NOT NULL & nvarchar(50)->nvarchar(max)
            await ctx.Database.MigrateAsync();

            var longNote = new string('Z', 500);
            await ctx.Database.ExecuteSqlInterpolatedAsync(
                $"INSERT INTO [dbo].[Widgets] ([Code], [Weight], [Note]) VALUES ({"W3"}, {5_000_000_000L}, {longNote});");

            var rows = await ctx.Database
                .SqlQueryRaw<WidgetRow>("SELECT [Code], [Weight], LEN([Note]) AS [NoteLen] FROM [dbo].[Widgets] ORDER BY [Code]")
                .ToListAsync();

            // Check new constraint rejects Weight = 0
            bool checkBlocked = false;
            try
            {
                await ctx.Database.ExecuteSqlRawAsync("INSERT INTO [dbo].[Widgets] ([Code], [Weight]) VALUES (N'BAD', 0);");
            }
            catch (SqlException)
            {
                checkBlocked = true;
            }

            // Verify renamed index exists in sys.indexes
            var newIdxExists = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM sys.indexes WHERE name = N'IX_Widgets_Note_New'")
                .SingleAsync();
            var oldIdxExists = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM sys.indexes WHERE name = N'IX_Widgets_Note_Old'")
                .SingleAsync();

            // Rollback back to Base (after deleting W3 which exceeds int/50)
            await ctx.Database.ExecuteSqlRawAsync("DELETE FROM [dbo].[Widgets] WHERE [Code] = N'W3';");
            await migrator.MigrateAsync("20260201000001_Base");

            var oldIdxBack = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM sys.indexes WHERE name = N'IX_Widgets_Note_Old'")
                .SingleAsync();

            return new { rows, checkBlocked, newIdxExists, oldIdxExists, oldIdxBack };
        }, log);

        Assert.Equal(3, result.rows.Count);
        Assert.Equal(10L, result.rows[0].Weight);
        Assert.Equal(5_000_000_000L, result.rows[2].Weight);
        Assert.Equal(500L, result.rows[2].NoteLen);
        Assert.True(result.checkBlocked);
        Assert.Equal(1, result.newIdxExists);
        Assert.Equal(0, result.oldIdxExists);
        Assert.Equal(1, result.oldIdxBack);
    }

    [Fact]
    public async Task Dapper_Advanced_Mars_Dynamic_OptionalProcParams_MultiResultProcWithOutAndReturn()
    {
        var result = await fx.RunDualAsync("DapAdv", async (connStr, _) =>
        {
            var marsBuilder = new SqlConnectionStringBuilder(connStr) { MultipleActiveResultSets = true };
            await using var conn = new SqlConnection(marsBuilder.ConnectionString);
            await conn.OpenAsync();

            await conn.ExecuteAsync("""
                CREATE TABLE dbo.Groups (Id INT PRIMARY KEY, Name NVARCHAR(50) NOT NULL);
                CREATE TABLE dbo.Items (Id INT IDENTITY(1,1) PRIMARY KEY, GroupId INT NOT NULL REFERENCES dbo.Groups(Id), Label NVARCHAR(50) NOT NULL);
                INSERT INTO dbo.Groups VALUES (1, N'G1'), (2, N'G2');
                INSERT INTO dbo.Items (GroupId, Label) VALUES (1, N'A'), (1, N'B'), (2, N'C');
                """);

            await conn.ExecuteAsync("""
                CREATE PROCEDURE dbo.usp_MultiOut
                    @GroupId INT,
                    @Prefix NVARCHAR(20) = N'DEF-',
                    @TotalItems INT OUTPUT
                AS
                BEGIN
                    SET NOCOUNT ON;
                    SELECT Id, Name FROM dbo.Groups WHERE Id = @GroupId;
                    SELECT Id, @Prefix + Label AS Tagged FROM dbo.Items WHERE GroupId = @GroupId ORDER BY Id;
                    SELECT @TotalItems = COUNT(*) FROM dbo.Items WHERE GroupId = @GroupId;
                    RETURN 7;
                END
                """);

            // 1. MARS: run nested query while iterating open DataReader on same connection
            var marsPairs = new List<string>();
            await using (var reader = await conn.ExecuteReaderAsync("SELECT Id, Name FROM dbo.Groups ORDER BY Id"))
            {
                while (await reader.ReadAsync())
                {
                    var gid = reader.GetInt32(0);
                    var gname = reader.GetString(1);
                    var labels = (await conn.QueryAsync<string>(
                        "SELECT Label FROM dbo.Items WHERE GroupId = @gid ORDER BY Id", new { gid })).ToList();
                    marsPairs.Add($"{gname}:{string.Join(",", labels)}");
                }
            }

            // 2. Stored proc with omitted default parameter + QueryMultiple + OUTPUT + RETURN value
            var p = new DynamicParameters();
            p.Add("@GroupId", 1, DbType.Int32);
            p.Add("@TotalItems", dbType: DbType.Int32, direction: ParameterDirection.Output);
            p.Add("@Ret", dbType: DbType.Int32, direction: ParameterDirection.ReturnValue);

            string procGroupName;
            List<string> procTagged;
            using (var multi = await conn.QueryMultipleAsync("dbo.usp_MultiOut", p, commandType: CommandType.StoredProcedure))
            {
                var g = await multi.ReadSingleAsync<dynamic>();
                procGroupName = (string)g.Name;
                procTagged = (await multi.ReadAsync<dynamic>()).Select(r => (string)r.Tagged).ToList();
            }

            // 3. Explicit SqlTransaction Savepoint via Dapper
            await using (var tx = (SqlTransaction)await conn.BeginTransactionAsync())
            {
                await conn.ExecuteAsync("INSERT INTO dbo.Items (GroupId, Label) VALUES (2, N'KEEP')", transaction: tx);
                tx.Save("sp1");
                await conn.ExecuteAsync("INSERT INTO dbo.Items (GroupId, Label) VALUES (2, N'UNDO')", transaction: tx);
                tx.Rollback("sp1");
                await tx.CommitAsync();
            }

            var g2Labels = (await conn.QueryAsync<string>(
                "SELECT Label FROM dbo.Items WHERE GroupId = 2 ORDER BY Id")).ToList();

            return new
            {
                marsPairs,
                procGroupName,
                procTagged,
                outTotal = p.Get<int>("@TotalItems"),
                retVal = p.Get<int>("@Ret"),
                g2Labels,
            };
        }, log);

        Assert.Equal(["G1:A,B", "G2:C"], result.marsPairs);
        Assert.Equal("G1", result.procGroupName);
        Assert.Equal(["DEF-A", "DEF-B"], result.procTagged);
        Assert.Equal(2, result.outTotal);
        Assert.Equal(7, result.retVal);
        Assert.Equal(["C", "KEEP"], result.g2Labels);
    }

    public sealed class WidgetRow
    {
        public string Code { get; set; } = "";
        public long Weight { get; set; }
        public long NoteLen { get; set; }
    }
}
