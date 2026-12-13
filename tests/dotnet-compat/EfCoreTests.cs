using System.ComponentModel.DataAnnotations;
using Microsoft.EntityFrameworkCore;
using Xunit;

namespace DotnetCompat;

public sealed class AppDbContext(DbContextOptions<AppDbContext> options) : DbContext(options)
{
    public DbSet<Customer> Customers => Set<Customer>();
    public DbSet<Order> Orders => Set<Order>();

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.Entity<Customer>(b =>
        {
            b.ToTable("EfCustomers");
            b.HasKey(x => x.Id);
            b.Property(x => x.Name).HasMaxLength(100).IsRequired();
            b.Property(x => x.RowVersion).IsRowVersion();
        });
        modelBuilder.Entity<Order>(b =>
        {
            b.ToTable("EfOrders");
            b.HasKey(x => x.Id);
            b.Property(x => x.Total).HasPrecision(18, 2);
            b.HasOne(x => x.Customer).WithMany(c => c.Orders).HasForeignKey(x => x.CustomerId);
        });
    }
}

public sealed class Customer
{
    public int Id { get; set; }
    public string Name { get; set; } = string.Empty;
    [Timestamp]
    public byte[] RowVersion { get; set; } = [];
    public List<Order> Orders { get; set; } = [];
}

public sealed class Order
{
    public int Id { get; set; }
    public int CustomerId { get; set; }
    public decimal Total { get; set; }
    public Customer Customer { get; set; } = null!;
}

[Collection("PocketTSQL")]
public sealed class EfCoreTests(PocketTSQLServerFixture fx)
{
    private AppDbContext CreateContext(string db = "EfCompatDb")
    {
        var opts = new DbContextOptionsBuilder<AppDbContext>()
            .UseSqlServer(fx.ConnectionString(db))
            .Options;
        return new AppDbContext(opts);
    }

    [Fact]
    public async Task EfCore_EnsureCreated_Crud_Batch_Include_Concurrency_ExecuteUpdate_Work()
    {
        // Create EfCompatDb first on master, then EnsureCreated
        await using (var masterOpts = new AppDbContext(
            new DbContextOptionsBuilder<AppDbContext>().UseSqlServer(fx.ConnectionString("master")).Options))
        {
            await masterOpts.Database.ExecuteSqlRawAsync("IF NOT EXISTS (SELECT 1 FROM sys.databases WHERE name = N'EfCompatDb') CREATE DATABASE EfCompatDb");
        }

        await using (var ctx = CreateContext())
        {
            await ctx.Database.EnsureDeletedAsync();
            await ctx.Database.EnsureCreatedAsync();

            // Multi-row insert (triggers EF Core OUTPUT INSERTED.* INTO @inserted0 or MERGE)
            var c1 = new Customer
            {
                Name = "Alpha",
                Orders = [new Order { Total = 10.50m }, new Order { Total = 20.25m }]
            };
            var c2 = new Customer
            {
                Name = "Beta",
                Orders = [new Order { Total = 99.99m }]
            };
            ctx.Customers.AddRange(c1, c2);
            await ctx.SaveChangesAsync();

            Assert.True(c1.Id > 0);
            Assert.True(c2.Id > c1.Id);
            Assert.Equal(8, c1.RowVersion.Length);
        }

        // LINQ queries + Include + Skip/Take
        await using (var ctx = CreateContext())
        {
            var list = await ctx.Customers
                .Include(c => c.Orders)
                .OrderBy(c => c.Id)
                .Skip(0)
                .Take(10)
                .ToListAsync();
            Assert.Equal(2, list.Count);
            Assert.Equal(2, list[0].Orders.Count);
            Assert.Equal(30.75m, list[0].Orders.Sum(o => o.Total));
        }

        // Optimistic concurrency via RowVersion
        await using (var ctxA = CreateContext())
        await using (var ctxB = CreateContext())
        {
            var a = await ctxA.Customers.OrderBy(c => c.Id).FirstAsync();
            var b = await ctxB.Customers.OrderBy(c => c.Id).FirstAsync();

            a.Name = "Alpha-1";
            await ctxA.SaveChangesAsync();

            b.Name = "Alpha-Stale";
            await Assert.ThrowsAsync<DbUpdateConcurrencyException>(() => ctxB.SaveChangesAsync());
        }

        // ExecuteUpdate & ExecuteDelete + Rollback
        await using (var ctx = CreateContext())
        {
            await ctx.Orders.Where(o => o.Total < 50m).ExecuteUpdateAsync(s => s.SetProperty(o => o.Total, o => o.Total + 5m));
            var updatedMin = await ctx.Orders.MinAsync(o => o.Total);
            Assert.Equal(15.50m, updatedMin);

            await using var tx = await ctx.Database.BeginTransactionAsync();
            await ctx.Orders.Where(o => o.Total < 30m).ExecuteDeleteAsync();
            Assert.Equal(1, await ctx.Orders.CountAsync());
            await tx.RollbackAsync();
        }

        await using (var ctx = CreateContext())
        {
            Assert.Equal(3, await ctx.Orders.CountAsync());
        }
    }
}
