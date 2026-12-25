using System.ComponentModel.DataAnnotations;
using Microsoft.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore.Infrastructure;
using Microsoft.EntityFrameworkCore.Migrations;
using Xunit;
using Xunit.Abstractions;

namespace EfCoreCompat;

// ============================================================================
// 1. EnsureCreated rich schema DbContext
// ============================================================================
public sealed class RichSchemaDbContext(DbContextOptions<RichSchemaDbContext> options) : DbContext(options)
{
    public DbSet<Tenant> Tenants => Set<Tenant>();
    public DbSet<Invoice> Invoices => Set<Invoice>();
    public DbSet<InvoiceLine> InvoiceLines => Set<InvoiceLine>();

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.HasSequence<int>("InvoiceNumbers", schema: "billing")
            .StartsAt(1000)
            .IncrementsBy(10);

        modelBuilder.Entity<Tenant>(b =>
        {
            b.ToTable("Tenants", "billing", tb =>
                tb.HasCheckConstraint("CK_Tenants_Code_NonEmpty", "LEN([Code]) >= 2"));
            b.HasKey(x => x.Id);
            b.Property(x => x.Id).HasDefaultValueSql("NEWID()");
            b.Property(x => x.Code).HasMaxLength(32).IsRequired();
            b.Property(x => x.Name).HasMaxLength(120).IsRequired();
            b.Property(x => x.Priority).HasDefaultValue(5);
            b.Property(x => x.CreatedAt).HasDefaultValueSql("GETUTCDATE()");
            b.HasIndex(x => x.Code).IsUnique().HasFilter("[DeletedAt] IS NULL");
        });

        modelBuilder.Entity<Invoice>(b =>
        {
            b.ToTable("Invoices", "billing");
            b.HasKey(x => x.Id);
            b.Property(x => x.InvoiceNo).HasDefaultValueSql("NEXT VALUE FOR [billing].[InvoiceNumbers]");
            b.Property(x => x.Subtotal).HasPrecision(18, 2);
            b.Property(x => x.Tax).HasPrecision(18, 2);
            b.Property(x => x.GrandTotal).HasPrecision(18, 2)
                .HasComputedColumnSql("[Subtotal] + [Tax]", stored: true);
            b.HasOne(x => x.Tenant).WithMany(t => t.Invoices)
                .HasForeignKey(x => x.TenantId)
                .OnDelete(DeleteBehavior.Restrict);
            b.HasIndex(x => new { x.TenantId, x.InvoiceNo })
                .IsUnique()
                .IncludeProperties(x => new { x.Subtotal, x.GrandTotal });
        });

        modelBuilder.Entity<InvoiceLine>(b =>
        {
            b.ToTable("InvoiceLines", "billing");
            b.HasKey(x => new { x.InvoiceId, x.LineNo });
            b.Property(x => x.Description).HasMaxLength(200).IsRequired();
            b.Property(x => x.UnitPrice).HasPrecision(18, 2);
            b.Property(x => x.LineTotal).HasPrecision(18, 2)
                .HasComputedColumnSql("[Qty] * [UnitPrice]", stored: false);
            b.HasOne(x => x.Invoice).WithMany(i => i.Lines)
                .HasForeignKey(x => x.InvoiceId)
                .OnDelete(DeleteBehavior.Cascade);
        });
    }
}

public sealed class Tenant
{
    public Guid Id { get; set; }
    public string Code { get; set; } = "";
    public string Name { get; set; } = "";
    public int Priority { get; set; }
    public DateTime CreatedAt { get; set; }
    public DateTime? DeletedAt { get; set; }
    public List<Invoice> Invoices { get; set; } = [];
}

public sealed class Invoice
{
    public int Id { get; set; }
    public Guid TenantId { get; set; }
    public int InvoiceNo { get; set; }
    public decimal Subtotal { get; set; }
    public decimal Tax { get; set; }
    public decimal GrandTotal { get; private set; }
    public Tenant Tenant { get; set; } = null!;
    public List<InvoiceLine> Lines { get; set; } = [];
}

public sealed class InvoiceLine
{
    public int InvoiceId { get; set; }
    public int LineNo { get; set; }
    public string Description { get; set; } = "";
    public int Qty { get; set; }
    public decimal UnitPrice { get; set; }
    public decimal LineTotal { get; private set; }
    public Invoice Invoice { get; set; } = null!;
}

// ============================================================================
// 2. Real Multi-Step EF Core Migrations DbContext
// ============================================================================
public sealed class RealMigrationsDbContext(DbContextOptions<RealMigrationsDbContext> options) : DbContext(options)
{
    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        // Schema is driven by the explicit Migration classes below.
    }
}

[DbContext(typeof(RealMigrationsDbContext))]
[Migration("20260101000001_CreateCatalog")]
public sealed class Mig01_CreateCatalog : Migration
{
    protected override void Up(MigrationBuilder migrationBuilder)
    {
        migrationBuilder.EnsureSchema(name: "shop");

        migrationBuilder.CreateSequence<int>(
            name: "SkuSeq",
            schema: "shop",
            startValue: 100L,
            incrementBy: 5);

        migrationBuilder.CreateTable(
            name: "Categories",
            schema: "shop",
            columns: table => new
            {
                Id = table.Column<int>(nullable: false)
                    .Annotation("SqlServer:Identity", "1, 1"),
                Slug = table.Column<string>(maxLength: 50, nullable: false),
                Title = table.Column<string>(maxLength: 100, nullable: false),
            },
            constraints: table =>
            {
                table.PrimaryKey("PK_Categories", x => x.Id);
            });

        migrationBuilder.CreateTable(
            name: "Products",
            schema: "shop",
            columns: table => new
            {
                Id = table.Column<int>(nullable: false)
                    .Annotation("SqlServer:Identity", "1, 1"),
                CategoryId = table.Column<int>(nullable: false),
                SkuNum = table.Column<int>(nullable: false, defaultValueSql: "NEXT VALUE FOR [shop].[SkuSeq]"),
                Name = table.Column<string>(maxLength: 80, nullable: false),
                Price = table.Column<decimal>(type: "decimal(18,2)", nullable: false, defaultValue: 0.00m),
                LegacyNote = table.Column<string>(maxLength: 60, nullable: false, defaultValue: "none"),
                Stock = table.Column<int>(nullable: false, defaultValue: 0),
            },
            constraints: table =>
            {
                table.PrimaryKey("PK_Products", x => x.Id);
                table.CheckConstraint("CK_Products_Price", "[Price] >= 0");
                table.ForeignKey(
                    name: "FK_Products_Categories_CategoryId",
                    column: x => x.CategoryId,
                    principalSchema: "shop",
                    principalTable: "Categories",
                    principalColumn: "Id",
                    onDelete: ReferentialAction.Cascade);
            });

        migrationBuilder.CreateIndex(
            name: "IX_Categories_Slug",
            schema: "shop",
            table: "Categories",
            column: "Slug",
            unique: true);

        migrationBuilder.CreateIndex(
            name: "IX_Products_CategoryId",
            schema: "shop",
            table: "Products",
            column: "CategoryId");

        migrationBuilder.InsertData(
            schema: "shop",
            table: "Categories",
            columns: ["Id", "Slug", "Title"],
            columnTypes: ["int", "nvarchar(50)", "nvarchar(100)"],
            values: new object[,]
            {
                { 1, "books", "Books" },
                { 2, "hardware", "Hardware" },
            });
    }

    protected override void Down(MigrationBuilder migrationBuilder)
    {
        migrationBuilder.DropTable(name: "Products", schema: "shop");
        migrationBuilder.DropTable(name: "Categories", schema: "shop");
        migrationBuilder.DropSequence(name: "SkuSeq", schema: "shop");
    }
}

[DbContext(typeof(RealMigrationsDbContext))]
[Migration("20260102000002_EvolveProducts")]
public sealed class Mig02_EvolveProducts : Migration
{
    protected override void Up(MigrationBuilder migrationBuilder)
    {
        // Add column with default value (backfills existing rows)
        migrationBuilder.AddColumn<string>(
            name: "Currency",
            schema: "shop",
            table: "Products",
            maxLength: 3,
            nullable: false,
            defaultValue: "USD");

        // AlterColumn that drops existing default constraint via sys.default_constraints + EXEC(N'ALTER TABLE ...')
        migrationBuilder.AlterColumn<decimal>(
            name: "Price",
            schema: "shop",
            table: "Products",
            type: "decimal(18,4)",
            nullable: false,
            defaultValue: 1.5000m,
            oldClrType: typeof(decimal),
            oldType: "decimal(18,2)",
            oldDefaultValue: 0.00m);

        // AlterColumn widening string length
        migrationBuilder.AlterColumn<string>(
            name: "Name",
            schema: "shop",
            table: "Products",
            maxLength: 200,
            nullable: false,
            oldClrType: typeof(string),
            oldMaxLength: 80);

        // DropColumn with a default constraint (triggers dynamic constraint drop SQL)
        migrationBuilder.DropColumn(
            name: "LegacyNote",
            schema: "shop",
            table: "Products");

        // RenameColumn (sp_rename)
        migrationBuilder.RenameColumn(
            name: "Stock",
            schema: "shop",
            table: "Products",
            newName: "InventoryCount");

        // UpdateData + custom SQL data migration
        migrationBuilder.UpdateData(
            schema: "shop",
            table: "Categories",
            keyColumns: ["Id"],
            keyColumnTypes: ["int"],
            keyValues: [2],
            columns: ["Title"],
            columnTypes: ["nvarchar(100)"],
            values: ["Computer Hardware"]);

        migrationBuilder.Sql("EXEC(N'INSERT INTO [shop].[Products] ([CategoryId], [Name], [Price], [InventoryCount], [Currency]) VALUES (1, N''Database Internals'', 49.9500, 12, N''USD'');');");
    }

    protected override void Down(MigrationBuilder migrationBuilder)
    {
        migrationBuilder.Sql("DELETE FROM [shop].[Products] WHERE [Name] = N'Database Internals';");

        migrationBuilder.UpdateData(
            schema: "shop",
            table: "Categories",
            keyColumns: ["Id"],
            keyColumnTypes: ["int"],
            keyValues: [2],
            columns: ["Title"],
            columnTypes: ["nvarchar(100)"],
            values: ["Hardware"]);

        migrationBuilder.RenameColumn(
            name: "InventoryCount",
            schema: "shop",
            table: "Products",
            newName: "Stock");

        migrationBuilder.AddColumn<string>(
            name: "LegacyNote",
            schema: "shop",
            table: "Products",
            maxLength: 60,
            nullable: false,
            defaultValue: "none");

        migrationBuilder.AlterColumn<string>(
            name: "Name",
            schema: "shop",
            table: "Products",
            maxLength: 80,
            nullable: false,
            oldClrType: typeof(string),
            oldMaxLength: 200);

        migrationBuilder.AlterColumn<decimal>(
            name: "Price",
            schema: "shop",
            table: "Products",
            type: "decimal(18,2)",
            nullable: false,
            defaultValue: 0.00m,
            oldClrType: typeof(decimal),
            oldType: "decimal(18,4)",
            oldDefaultValue: 1.5000m);

        migrationBuilder.DropColumn(
            name: "Currency",
            schema: "shop",
            table: "Products");
    }
}

[DbContext(typeof(RealMigrationsDbContext))]
[Migration("20260103000003_RenameAndIndex")]
public sealed class Mig03_RenameAndIndex : Migration
{
    protected override void Up(MigrationBuilder migrationBuilder)
    {
        migrationBuilder.DropIndex(
            name: "IX_Products_CategoryId",
            schema: "shop",
            table: "Products");

        migrationBuilder.CreateIndex(
            name: "IX_Products_CategoryId_Currency",
            schema: "shop",
            table: "Products",
            columns: ["CategoryId", "Currency"]);

        migrationBuilder.CreateTable(
            name: "AuditLogs",
            schema: "shop",
            columns: table => new
            {
                Id = table.Column<long>(nullable: false)
                    .Annotation("SqlServer:Identity", "1, 1"),
                Message = table.Column<string>(maxLength: 250, nullable: false),
            },
            constraints: table =>
            {
                table.PrimaryKey("PK_AuditLogs", x => x.Id);
            });

        migrationBuilder.RenameTable(
            name: "AuditLogs",
            schema: "shop",
            newName: "CatalogAuditLogs",
            newSchema: "shop");
    }

    protected override void Down(MigrationBuilder migrationBuilder)
    {
        migrationBuilder.RenameTable(
            name: "CatalogAuditLogs",
            schema: "shop",
            newName: "AuditLogs",
            newSchema: "shop");

        migrationBuilder.DropTable(
            name: "AuditLogs",
            schema: "shop");

        migrationBuilder.DropIndex(
            name: "IX_Products_CategoryId_Currency",
            schema: "shop",
            table: "Products");

        migrationBuilder.CreateIndex(
            name: "IX_Products_CategoryId",
            schema: "shop",
            table: "Products",
            column: "CategoryId");
    }
}

[Collection("OrmCompat")]
public sealed class EfCoreMigrationSuite(OrmServerFixture fx, ITestOutputHelper log)
{
    [Fact]
    public async Task EnsureCreated_RichSchema_Constraints_FilteredIndex_Computed_Sequences()
    {
        var result = await fx.RunDualAsync("EfEnsureRich", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<RichSchemaDbContext>()
                .UseSqlServer(connStr)
                .Options;

            await using var ctx = new RichSchemaDbContext(opts);
            var created = await ctx.Database.EnsureCreatedAsync();
            var createdAgain = await ctx.Database.EnsureCreatedAsync();

            var t1 = new Tenant { Code = "ACME", Name = "Acme Corp" };
            var t2 = new Tenant { Code = "ACME", Name = "Acme Archived", DeletedAt = new DateTime(2025, 1, 1, 0, 0, 0, DateTimeKind.Utc) };
            ctx.Tenants.AddRange(t1, t2);
            await ctx.SaveChangesAsync();

            // Filtered unique index allows duplicate Code when DeletedAt IS NOT NULL,
            // but must reject a second active tenant with Code = "ACME".
            bool dupActiveRejected = false;
            try
            {
                ctx.Tenants.Add(new Tenant { Code = "ACME", Name = "Acme Duplicate" });
                await ctx.SaveChangesAsync();
            }
            catch (DbUpdateException)
            {
                dupActiveRejected = true;
                ctx.ChangeTracker.Clear();
            }

            // Check constraint rejects 1-char Code
            bool checkRejected = false;
            try
            {
                ctx.Tenants.Add(new Tenant { Code = "X", Name = "Too Short" });
                await ctx.SaveChangesAsync();
            }
            catch (DbUpdateException)
            {
                checkRejected = true;
                ctx.ChangeTracker.Clear();
            }

            // Sequences + Stored & Virtual Computed Columns + Composite PK
            var inv1 = new Invoice
            {
                TenantId = t1.Id,
                Subtotal = 100.00m,
                Tax = 18.00m,
                Lines =
                [
                    new InvoiceLine { LineNo = 1, Description = "Widget", Qty = 3, UnitPrice = 20.00m },
                    new InvoiceLine { LineNo = 2, Description = "Gadget", Qty = 2, UnitPrice = 20.00m },
                ]
            };
            var inv2 = new Invoice
            {
                TenantId = t1.Id,
                Subtotal = 50.00m,
                Tax = 9.00m,
            };
            ctx.Invoices.AddRange(inv1, inv2);
            await ctx.SaveChangesAsync();

            await using var readCtx = new RichSchemaDbContext(opts);
            var invoices = await readCtx.Invoices
                .Include(i => i.Lines.OrderBy(l => l.LineNo))
                .OrderBy(i => i.InvoiceNo)
                .ToListAsync();

            // Cascade delete removes InvoiceLines when Invoice is deleted
            readCtx.Invoices.Remove(invoices[0]);
            await readCtx.SaveChangesAsync();
            var remainingLines = await readCtx.InvoiceLines.CountAsync();

            // Restrict delete prevents deleting Tenant while inv2 still references it (use fresh context so DB FK enforces it)
            bool restrictRejected = false;
            await using (var delCtx = new RichSchemaDbContext(opts))
            {
                try
                {
                    var tenantToDelete = await delCtx.Tenants.SingleAsync(t => t.Id == t1.Id);
                    delCtx.Tenants.Remove(tenantToDelete);
                    await delCtx.SaveChangesAsync();
                }
                catch (DbUpdateException)
                {
                    restrictRejected = true;
                }
            }

            return new
            {
                created,
                createdAgain,
                t1HasGuid = t1.Id != Guid.Empty,
                t1PriorityDefault = t1.Priority,
                dupActiveRejected,
                checkRejected,
                restrictRejected,
                invoiceNos = invoices.Select(i => i.InvoiceNo).ToList(),
                grandTotals = invoices.Select(i => i.GrandTotal).ToList(),
                firstInvLineTotals = invoices[0].Lines.Select(l => l.LineTotal).ToList(),
                remainingLines,
            };
        }, log);

        Assert.True(result.created);
        Assert.False(result.createdAgain);
        Assert.True(result.t1HasGuid);
        Assert.Equal(5, result.t1PriorityDefault);
        Assert.True(result.dupActiveRejected);
        Assert.True(result.checkRejected);
        Assert.True(result.restrictRejected);
        Assert.Equal([1000, 1010], result.invoiceNos);
        Assert.Equal([118.00m, 59.00m], result.grandTotals);
        Assert.Equal([60.00m, 40.00m], result.firstInvLineTotals);
        Assert.Equal(0, result.remainingLines);
    }

    [Fact]
    public async Task Migrations_FullLifecycle_Forward_Alter_Rename_Rollback_Reapply()
    {
        var result = await fx.RunDualAsync("EfMigFull", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<RealMigrationsDbContext>()
                .UseSqlServer(connStr, s => s.MigrationsHistoryTable("__EFMigrationsHistory", "shop"))
                .Options;

            await using var ctx = new RealMigrationsDbContext(opts);
            var migrator = ctx.GetService<IMigrator>();

            var pendingBefore = (await ctx.Database.GetPendingMigrationsAsync()).ToList();

            // Migrate step 1 only
            await migrator.MigrateAsync("20260101000001_CreateCatalog");
            await ctx.Database.ExecuteSqlRawAsync(
                "INSERT INTO [shop].[Products] ([CategoryId], [Name]) VALUES (1, N'Zero Price Seed');");

            var appliedAfter1 = (await ctx.Database.GetAppliedMigrationsAsync()).ToList();

            // Migrate all the way to step 3 (exercises AlterColumn default drop, DropColumn default drop, RenameColumn, RenameTable, DropIndex/CreateIndex, UpdateData, Sql)
            await ctx.Database.MigrateAsync();
            var appliedAfter3 = (await ctx.Database.GetAppliedMigrationsAsync()).ToList();
            var pendingAfter3 = (await ctx.Database.GetPendingMigrationsAsync()).ToList();

            // Insert row relying on new default Price = 1.5000 and sequence SkuSeq and Currency = 'USD'
            await ctx.Database.ExecuteSqlRawAsync(
                "INSERT INTO [shop].[Products] ([CategoryId], [Name]) VALUES (2, N'NVMe SSD');");
            await ctx.Database.ExecuteSqlRawAsync(
                "INSERT INTO [shop].[CatalogAuditLogs] ([Message]) VALUES (N'Migration 3 applied');");

            var productsAfter3 = await ctx.Database
                .SqlQueryRaw<ProductRow>(
                    "SELECT [Name], [Price], [InventoryCount], [Currency], [SkuNum] FROM [shop].[Products] ORDER BY [Id]")
                .ToListAsync();
            var cat2TitleAfter3 = await ctx.Database
                .SqlQueryRaw<string>("SELECT [Title] AS [Value] FROM [shop].[Categories] WHERE [Id] = 2")
                .SingleAsync();
            var auditCount = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM [shop].[CatalogAuditLogs]")
                .SingleAsync();

            // Rollback to step 1
            await migrator.MigrateAsync("20260101000001_CreateCatalog");
            var appliedAfterRollback = (await ctx.Database.GetAppliedMigrationsAsync()).ToList();
            var cat2TitleAfterRollback = await ctx.Database
                .SqlQueryRaw<string>("SELECT [Title] AS [Value] FROM [shop].[Categories] WHERE [Id] = 2")
                .SingleAsync();
            var prodCountAfterRollback = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM [shop].[Products]")
                .SingleAsync();

            // Re-apply forward to latest
            await ctx.Database.MigrateAsync();
            var appliedAfterReapply = (await ctx.Database.GetAppliedMigrationsAsync()).ToList();

            return new
            {
                pendingBefore,
                appliedAfter1,
                appliedAfter3,
                pendingAfter3,
                productsAfter3,
                cat2TitleAfter3,
                auditCount,
                appliedAfterRollback,
                cat2TitleAfterRollback,
                prodCountAfterRollback,
                appliedAfterReapply,
            };
        }, log);

        Assert.Equal(3, result.pendingBefore.Count);
        Assert.Single(result.appliedAfter1);
        Assert.Equal(3, result.appliedAfter3.Count);
        Assert.Empty(result.pendingAfter3);
        Assert.Equal("Computer Hardware", result.cat2TitleAfter3);
        Assert.Equal(1, result.auditCount);
        Assert.Equal(3, result.productsAfter3.Count);
        Assert.Equal(1.5000m, result.productsAfter3[2].Price);
        Assert.Equal("USD", result.productsAfter3[0].Currency);
        Assert.Single(result.appliedAfterRollback);
        Assert.Equal("Hardware", result.cat2TitleAfterRollback);
        Assert.Equal(2, result.prodCountAfterRollback);
        Assert.Equal(3, result.appliedAfterReapply.Count);
    }

    [Fact]
    public async Task Migrations_IdempotentScript_RunsCleanlyTwice()
    {
        var result = await fx.RunDualAsync("EfMigIdem", async (connStr, isRef) =>
        {
            var opts = new DbContextOptionsBuilder<RealMigrationsDbContext>()
                .UseSqlServer(connStr)
                .Options;

            await using var ctx = new RealMigrationsDbContext(opts);
            var migrator = ctx.GetService<IMigrator>();
            var script = migrator.GenerateScript(
                fromMigration: null,
                toMigration: null,
                options: MigrationsSqlGenerationOptions.Idempotent);

            // Split on GO batches just like sqlcmd / deployment pipelines
            var batches = SplitGoBatches(script);
            Assert.NotEmpty(batches);

            // Execute the entire idempotent script TWICE
            for (int pass = 0; pass < 2; pass++)
            {
                for (int i = 0; i < batches.Count; i++)
                {
                    try
                    {
                        await ctx.Database.ExecuteSqlRawAsync(batches[i]);
                    }
                    catch (Exception ex)
                    {
                        log.WriteLine($"[isReference={isRef}] Failed pass={pass} batch={i}:\n{batches[i]}\nError: {ex.Message}");
                        throw;
                    }
                }
            }

            var applied = (await ctx.Database.GetAppliedMigrationsAsync()).ToList();
            var prodCount = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM [shop].[Products]")
                .SingleAsync();
            var catCount = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM [shop].[Categories]")
                .SingleAsync();

            return new { applied, prodCount, catCount };
        }, log);

        Assert.Equal(3, result.applied.Count);
        Assert.Equal(1, result.prodCount);
        Assert.Equal(2, result.catCount);
    }

    private static List<string> SplitGoBatches(string script)
    {
        var batches = new List<string>();
        var current = new List<string>();
        foreach (var rawLine in script.Replace("\r\n", "\n").Split('\n'))
        {
            if (string.Equals(rawLine.Trim(), "GO", StringComparison.OrdinalIgnoreCase))
            {
                var sql = string.Join('\n', current).Trim();
                if (!string.IsNullOrEmpty(sql))
                    batches.Add(sql);
                current.Clear();
            }
            else
            {
                current.Add(rawLine);
            }
        }
        var tail = string.Join('\n', current).Trim();
        if (!string.IsNullOrEmpty(tail))
            batches.Add(tail);
        return batches;
    }

    public sealed class ProductRow
    {
        public string Name { get; set; } = "";
        public decimal Price { get; set; }
        public int InventoryCount { get; set; }
        public string Currency { get; set; } = "";
        public int SkuNum { get; set; }
    }
}
