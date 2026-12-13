using System.ComponentModel.DataAnnotations;
using Microsoft.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore.Infrastructure;
using Microsoft.EntityFrameworkCore.Migrations;
using Xunit;

namespace DotnetCompat;

public sealed class AddressInfo
{
    public string City { get; set; } = "";
    public string Country { get; set; } = "";
}

public sealed class AccountMetadata
{
    public string Tier { get; set; } = "free";
    public int Quota { get; set; } = 100;
}

public sealed class MigCustomer
{
    public int Id { get; set; }
    [MaxLength(100)]
    public string Name { get; set; } = "";
    public AddressInfo PrimaryAddress { get; set; } = new();
    public AccountMetadata Meta { get; set; } = new();
}

public abstract class ContentItem
{
    public int Id { get; set; }
    [MaxLength(120)]
    public string Title { get; set; } = "";
}

public sealed class ArticleItem : ContentItem
{
    public string Body { get; set; } = "";
}

public sealed class VideoItem : ContentItem
{
    public int DurationSeconds { get; set; }
}

public sealed class MigrationDbContext(DbContextOptions<MigrationDbContext> options) : DbContext(options)
{
    public DbSet<MigCustomer> MigCustomers => Set<MigCustomer>();
    public DbSet<ContentItem> ContentItems => Set<ContentItem>();

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.Entity<MigCustomer>(b =>
        {
            b.ToTable("MigCustomers");
            b.OwnsOne(c => c.PrimaryAddress);
            b.OwnsOne(c => c.Meta, nb => nb.ToJson());
        });
        modelBuilder.Entity<ContentItem>(b =>
        {
            b.ToTable("ContentItems");
            b.HasDiscriminator<string>("Kind")
                .HasValue<ArticleItem>("Article")
                .HasValue<VideoItem>("Video");
        });
    }
}

[DbContext(typeof(MigrationDbContext))]
[Migration("20260101000001_Initial")]
public sealed class InitialMig : Migration
{
    protected override void Up(MigrationBuilder migrationBuilder)
    {
        migrationBuilder.CreateTable(
            name: "MigLedger",
            columns: table => new
            {
                Id = table.Column<int>(nullable: false)
                    .Annotation("SqlServer:Identity", "1, 1"),
                Title = table.Column<string>(maxLength: 100, nullable: false),
            },
            constraints: table =>
            {
                table.PrimaryKey("PK_MigLedger", x => x.Id);
            });
    }

    protected override void Down(MigrationBuilder migrationBuilder)
    {
        migrationBuilder.DropTable(name: "MigLedger");
    }
}

[DbContext(typeof(MigrationDbContext))]
[Migration("20260102000002_AddNotes")]
public sealed class AddNotesMig : Migration
{
    protected override void Up(MigrationBuilder migrationBuilder)
    {
        migrationBuilder.AddColumn<string>(
            name: "Notes",
            table: "MigLedger",
            maxLength: 200,
            nullable: true);
    }

    protected override void Down(MigrationBuilder migrationBuilder)
    {
        migrationBuilder.DropColumn(name: "Notes", table: "MigLedger");
    }
}

[Collection("PocketTSQL")]
public sealed class EfCoreMigrationsTests(PocketTSQLServerFixture fx)
{
    private const string MigDb = "EfMigCompatDb";
    private const string ModelDb = "EfModelCompatDb";

    private MigrationDbContext CreateContext(string db = MigDb)
    {
        var opts = new DbContextOptionsBuilder<MigrationDbContext>()
            .UseSqlServer(fx.ConnectionString(db, encrypt: false, pooling: false))
            .Options;
        return new MigrationDbContext(opts);
    }

    [Fact]
    public async Task EfCore10_IMigrator_Forward_Rollback_OwnsOne_Tph_ToJson()
    {
        await using (var setup = new Microsoft.Data.SqlClient.SqlConnection(fx.ConnectionString(encrypt: false, pooling: false)))
        {
            await setup.OpenAsync();
            await using var cmd = new Microsoft.Data.SqlClient.SqlCommand($"""
                IF DB_ID('{MigDb}') IS NOT NULL DROP DATABASE [{MigDb}];
                CREATE DATABASE [{MigDb}];
                IF DB_ID('{ModelDb}') IS NOT NULL DROP DATABASE [{ModelDb}];
                CREATE DATABASE [{ModelDb}];
                """, setup);
            await cmd.ExecuteNonQueryAsync();
        }

        // 1. Real IMigrator forward + rollback
        await using (var ctx = CreateContext(MigDb))
        {
            var migrator = ctx.GetService<IMigrator>();
            await migrator.MigrateAsync("20260102000002_AddNotes");

            await ctx.Database.ExecuteSqlRawAsync("INSERT INTO dbo.MigLedger (Title, Notes) VALUES (N'Init', N'Hello')");
            var count = await ctx.Database.SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM dbo.MigLedger WHERE Notes = N'Hello'").SingleAsync();
            Assert.Equal(1, count);

            var histCount = await ctx.Database.SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM dbo.__EFMigrationsHistory").SingleAsync();
            Assert.Equal(2, histCount);

            // Rollback M002
            await migrator.MigrateAsync("20260101000001_Initial");
            var histAfterRollback = await ctx.Database.SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM dbo.__EFMigrationsHistory").SingleAsync();
            Assert.Equal(1, histAfterRollback);
        }

        // 2. EnsureCreated + OwnsOne + ToJson + TPH + FromSqlInterpolated + ExecuteUpdate/Delete
        await using (var ctx = CreateContext(ModelDb))
        {
            await ctx.Database.EnsureCreatedAsync();

            ctx.MigCustomers.Add(new MigCustomer
            {
                Name = "Ayse",
                PrimaryAddress = new AddressInfo { City = "Istanbul", Country = "TR" },
                Meta = new AccountMetadata { Tier = "pro", Quota = 500 },
            });
            ctx.ContentItems.Add(new ArticleItem { Title = "EF10", Body = "Deep dive" });
            ctx.ContentItems.Add(new VideoItem { Title = "Demo", DurationSeconds = 95 });
            await ctx.SaveChangesAsync();
        }

        await using (var ctx = CreateContext(ModelDb))
        {
            var c = await ctx.MigCustomers.SingleAsync();
            Assert.Equal("Istanbul", c.PrimaryAddress.City);
            Assert.Equal("pro", c.Meta.Tier);
            Assert.Equal(500, c.Meta.Quota);

            var vids = await ctx.ContentItems.OfType<VideoItem>().ToListAsync();
            Assert.Single(vids);
            Assert.Equal(95, vids[0].DurationSeconds);

            var searchCity = "Istanbul";
            var bySql = await ctx.MigCustomers
                .FromSqlInterpolated($"SELECT * FROM [MigCustomers] WHERE [PrimaryAddress_City] = {searchCity}")
                .SingleAsync();
            Assert.Equal("Ayse", bySql.Name);

            await ctx.ContentItems.OfType<VideoItem>()
                .ExecuteUpdateAsync(s => s.SetProperty(v => v.DurationSeconds, 120));
            Assert.Equal(120, (await ctx.ContentItems.OfType<VideoItem>().AsNoTracking().SingleAsync()).DurationSeconds);

            await ctx.ContentItems.OfType<ArticleItem>().ExecuteDeleteAsync();
            Assert.Equal(1, await ctx.ContentItems.CountAsync());
        }
    }
}
