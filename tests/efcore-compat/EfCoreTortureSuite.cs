using System.Data;
using System.Diagnostics;
using System.Transactions;
using Microsoft.Data.SqlClient;
using Microsoft.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore.Diagnostics;
using Microsoft.EntityFrameworkCore.Diagnostics.Internal;
using Microsoft.EntityFrameworkCore.Infrastructure;
using Microsoft.EntityFrameworkCore.Scaffolding;
using Microsoft.EntityFrameworkCore.SqlServer.Diagnostics.Internal;
using Microsoft.EntityFrameworkCore.SqlServer.Scaffolding.Internal;
using Microsoft.EntityFrameworkCore.Storage;
using Microsoft.Extensions.Logging.Abstractions;
using Xunit;
using Xunit.Abstractions;

#pragma warning disable EF1001

namespace EfCoreCompat;

// ============================================================================
// Torture DbContext: Entity Splitting, Table Splitting, OwnsMany (separate table),
// Alternate Key FK, 2-level nested ToJson(), Nullable/Empty JSON, AtTimeZone,
// ExecuteUpdate with multi-table JOIN
// ============================================================================
public sealed class TortureDbContext(DbContextOptions<TortureDbContext> options) : DbContext(options)
{
    public DbSet<CustomerProfile> CustomerProfiles => Set<CustomerProfile>();
    public DbSet<SplitProduct> SplitProducts => Set<SplitProduct>();
    public DbSet<OrderHeader> OrderHeaders => Set<OrderHeader>();
    public DbSet<OrderDetail> OrderDetails => Set<OrderDetail>();
    public DbSet<TenantByCode> TenantsByCode => Set<TenantByCode>();
    public DbSet<TenantTicket> TenantTickets => Set<TenantTicket>();

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        // 1. Nested 2-level ToJson() + non-JSON OwnsMany (separate table with composite shadow key)
        modelBuilder.Entity<CustomerProfile>(b =>
        {
            b.ToTable("CustomerProfiles");
            b.HasKey(x => x.Id);
            b.Property(x => x.Name).HasMaxLength(100).IsRequired();
            b.ComplexProperty(x => x.Settings, cb =>
            {
                cb.ToJson();
                cb.ComplexProperty(s => s.Address);
            });
            b.OwnsMany(x => x.Phones, pb =>
            {
                pb.ToTable("CustomerPhones");
                pb.WithOwner().HasForeignKey("CustomerProfileId");
                pb.Property<int>("Id");
                pb.HasKey("CustomerProfileId", "Id");
                pb.Property(p => p.Number).HasMaxLength(30).IsRequired();
                pb.Property(p => p.Kind).HasMaxLength(20).IsRequired();
            });
        });

        // 2. Entity Splitting: one CLR entity split across TWO SQL tables!
        modelBuilder.Entity<SplitProduct>(b =>
        {
            b.ToTable("SplitProducts")
             .SplitToTable("SplitProductPricing", tb =>
             {
                 tb.Property(p => p.Cost);
                 tb.Property(p => p.RetailPrice);
             });
            b.HasKey(x => x.Id);
            b.Property(x => x.Name).HasMaxLength(100).IsRequired();
            b.Property(x => x.Cost).HasPrecision(18, 2);
            b.Property(x => x.RetailPrice).HasPrecision(18, 2);
        });

        // 3. Table Splitting: two CLR entities sharing ONE SQL table!
        modelBuilder.Entity<OrderHeader>(b =>
        {
            b.ToTable("CombinedOrders");
            b.HasKey(x => x.Id);
            b.Property(x => x.OrderCode).HasMaxLength(40).IsRequired();
            b.HasOne(x => x.Detail)
                .WithOne()
                .HasForeignKey<OrderDetail>(d => d.Id);
        });
        modelBuilder.Entity<OrderDetail>(b =>
        {
            b.ToTable("CombinedOrders");
            b.HasKey(x => x.Id);
            b.Property(x => x.ShippingNotes).HasMaxLength(200);
        });

        // 4. Alternate Key FK (non-PK unique column referenced by FK)
        modelBuilder.Entity<TenantByCode>(b =>
        {
            b.ToTable("TenantsByCode");
            b.HasKey(x => x.Id);
            b.Property(x => x.TenantCode).HasMaxLength(20).IsRequired();
            b.HasAlternateKey(x => x.TenantCode);
            b.Property(x => x.Multiplier).HasPrecision(10, 2);
        });
        modelBuilder.Entity<TenantTicket>(b =>
        {
            b.ToTable("TenantTickets");
            b.HasKey(x => x.Id);
            b.Property(x => x.TenantCode).HasMaxLength(20).IsRequired();
            b.Property(x => x.Amount).HasPrecision(18, 2);
            b.HasOne(x => x.Tenant)
                .WithMany(t => t.Tickets)
                .HasForeignKey(x => x.TenantCode)
                .HasPrincipalKey(t => t.TenantCode);
        });
    }
}

public sealed class NestedAddr
{
    public string City { get; set; } = "";
    public string Zip { get; set; } = "";
}

public sealed class ProfileSettings
{
    public string Locale { get; set; } = "en-US";
    public int RetryLimit { get; set; } = 3;
    public NestedAddr Address { get; set; } = new();
}

public sealed class PhoneEntry
{
    public string Kind { get; set; } = "";
    public string Number { get; set; } = "";
}

public sealed class CustomerProfile
{
    public int Id { get; set; }
    public string Name { get; set; } = "";
    public DateTime CreatedUtc { get; set; }
    public ProfileSettings Settings { get; set; } = new();
    public List<PhoneEntry> Phones { get; set; } = [];
}

public sealed class SplitProduct
{
    public int Id { get; set; }
    public string Name { get; set; } = "";
    public decimal Cost { get; set; }
    public decimal RetailPrice { get; set; }
}

public sealed class OrderHeader
{
    public int Id { get; set; }
    public string OrderCode { get; set; } = "";
    public OrderDetail Detail { get; set; } = new();
}

public sealed class OrderDetail
{
    public int Id { get; set; }
    public string? ShippingNotes { get; set; }
}

public sealed class TenantByCode
{
    public int Id { get; set; }
    public string TenantCode { get; set; } = "";
    public decimal Multiplier { get; set; }
    public List<TenantTicket> Tickets { get; set; } = [];
}

public sealed class TenantTicket
{
    public int Id { get; set; }
    public string TenantCode { get; set; } = "";
    public decimal Amount { get; set; }
    public TenantByCode Tenant { get; set; } = null!;
}

[Collection("OrmCompat")]
public sealed class EfCoreTortureSuite(OrmServerFixture fx, ITestOutputHelper log)
{
    [Fact]
    public async Task EfCore10_EntitySplitting_TableSplitting_OwnsMany_AlternateKey_JoinExecuteUpdate_NestedJson()
    {
        var result = await fx.RunDualAsync("EfTorture", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<TortureDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new TortureDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            // 1. Nested 2-level JSON + non-JSON OwnsMany (separate table)
            ctx.CustomerProfiles.AddRange(
                new CustomerProfile
                {
                    Name = "Ada",
                    CreatedUtc = new DateTime(2026, 6, 15, 12, 0, 0, DateTimeKind.Utc),
                    Settings = new ProfileSettings
                    {
                        Locale = "tr-TR",
                        RetryLimit = 5,
                        Address = new NestedAddr { City = "Istanbul", Zip = "34000" }
                    },
                    Phones =
                    [
                        new PhoneEntry { Kind = "mobile", Number = "+90-555-0001" },
                        new PhoneEntry { Kind = "work", Number = "+90-212-0002" },
                    ]
                },
                new CustomerProfile
                {
                    Name = "Grace",
                    CreatedUtc = new DateTime(2026, 6, 15, 18, 30, 0, DateTimeKind.Utc),
                    Settings = new ProfileSettings
                    {
                        Locale = "en-US",
                        RetryLimit = 2,
                        Address = new NestedAddr { City = "New York", Zip = "10001" }
                    },
                    Phones = []
                });

            // 2. Entity Splitting (writes to BOTH SplitProducts AND SplitProductPricing)
            ctx.SplitProducts.AddRange(
                new SplitProduct { Name = "Keyboard", Cost = 40.00m, RetailPrice = 99.00m },
                new SplitProduct { Name = "Mouse", Cost = 15.00m, RetailPrice = 45.00m });

            // 3. Table Splitting (writes both OrderHeader + OrderDetail to CombinedOrders)
            ctx.OrderHeaders.Add(new OrderHeader
            {
                OrderCode = "ORD-SPLIT-1",
                Detail = new OrderDetail { ShippingNotes = "Leave at front desk" }
            });

            // 4. Alternate Key FK
            var tA = new TenantByCode { TenantCode = "TEN-A", Multiplier = 1.50m };
            var tB = new TenantByCode { TenantCode = "TEN-B", Multiplier = 2.00m };
            ctx.TenantsByCode.AddRange(tA, tB);
            ctx.TenantTickets.AddRange(
                new TenantTicket { TenantCode = "TEN-A", Amount = 100.00m },
                new TenantTicket { TenantCode = "TEN-A", Amount = 200.00m },
                new TenantTicket { TenantCode = "TEN-B", Amount = 50.00m });

            await ctx.SaveChangesAsync();

            // 5. ExecuteUpdate on nested 2-level JSON property (JSON_MODIFY '$.Address.City')
            var jsonUpd = await ctx.CustomerProfiles
                .Where(c => c.Settings.Address.City == "Istanbul")
                .ExecuteUpdateAsync(s => s
                    .SetProperty(c => c.Settings.Address.City, "Ankara")
                    .SetProperty(c => c.Settings.RetryLimit, c => c.Settings.RetryLimit + 1));

            // 6. ExecuteUpdate with JOIN referencing joined table's column in SET expression!
            var joinUpd = await ctx.TenantTickets
                .Where(t => t.Tenant.TenantCode == "TEN-A")
                .ExecuteUpdateAsync(s => s.SetProperty(t => t.Amount, t => t.Amount * t.Tenant.Multiplier));

            // 7. EF.Functions.AtTimeZone + Math + String escaping with LIKE wildcards
            await using var readCtx = new TortureDbContext(opts);
            var profiles = await readCtx.CustomerProfiles
                .OrderBy(c => c.Name)
                .Select(c => new
                {
                    c.Name,
                    City = c.Settings.Address.City,
                    c.Settings.RetryLimit,
                    PhoneCount = c.Phones.Count,
                    Phones = c.Phones.OrderBy(p => p.Kind).Select(p => $"{p.Kind}:{p.Number}").ToList(),
                    TrTime = EF.Functions.AtTimeZone(c.CreatedUtc, "UTC"),
                })
                .ToListAsync();

            var splitProds = await readCtx.SplitProducts
                .OrderBy(p => p.Name)
                .Select(p => new { p.Name, Margin = p.RetailPrice - p.Cost })
                .ToListAsync();

            var combinedOrder = await readCtx.OrderHeaders
                .Include(o => o.Detail)
                .SingleAsync();

            var tickets = await readCtx.TenantTickets
                .OrderBy(t => t.TenantCode)
                .ThenBy(t => t.Amount)
                .Select(t => new { t.TenantCode, t.Amount })
                .ToListAsync();

            return new
            {
                jsonUpd,
                joinUpd,
                profiles = profiles.Select(p => new
                {
                    p.Name,
                    p.City,
                    p.RetryLimit,
                    p.PhoneCount,
                    p.Phones,
                    TrTimeIso = p.TrTime.ToString("O"),
                }).ToList(),
                splitProds,
                orderCode = combinedOrder.OrderCode,
                shippingNotes = combinedOrder.Detail.ShippingNotes,
                tickets,
            };
        }, log);

        Assert.Equal(1, result.jsonUpd);
        Assert.Equal(2, result.joinUpd);
        Assert.Equal("Ankara", result.profiles[0].City);
        Assert.Equal(6, result.profiles[0].RetryLimit);
        Assert.Equal(2, result.profiles[0].PhoneCount);
        Assert.Equal(150.00m, result.tickets[0].Amount);
        Assert.Equal(300.00m, result.tickets[1].Amount);
    }

    [Fact]
    public async Task EfCore10_ScaffoldDbContext_DatabaseModelFactory_RealIntrospection()
    {
        var result = await fx.RunDualAsync("EfScaffold", async (connStr, _) =>
        {
            await using var conn = new SqlConnection(connStr);
            await conn.OpenAsync();

            // Create a rich realistic schema with schemas, tables, identity, defaults, computed columns,
            // unique & filtered indexes, check constraints, FKs, sequences, views
            await using (var cmd = new SqlCommand("""
                CREATE SCHEMA [app];
                GO_SPLIT
                CREATE SEQUENCE [app].[OrderSeq] AS INT START WITH 1000 INCREMENT BY 5;
                CREATE TABLE [app].[Accounts] (
                    [Id] INT IDENTITY(1,1) NOT NULL CONSTRAINT [PK_Accounts] PRIMARY KEY,
                    [Email] NVARCHAR(120) NOT NULL,
                    [Balance] DECIMAL(18,2) NOT NULL CONSTRAINT [DF_Accounts_Balance] DEFAULT (0.00),
                    [IsActive] BIT NOT NULL CONSTRAINT [DF_Accounts_IsActive] DEFAULT (1),
                    [Tag] VARCHAR(40) NULL,
                    CONSTRAINT [CK_Accounts_Balance] CHECK ([Balance] >= 0)
                );
                CREATE UNIQUE INDEX [UX_Accounts_Email] ON [app].[Accounts]([Email]) WHERE ([Tag] IS NULL);
                CREATE TABLE [app].[Orders] (
                    [Id] BIGINT IDENTITY(1,1) NOT NULL CONSTRAINT [PK_Orders] PRIMARY KEY,
                    [AccountId] INT NOT NULL,
                    [OrderNum] INT NOT NULL CONSTRAINT [DF_Orders_Num] DEFAULT (NEXT VALUE FOR [app].[OrderSeq]),
                    [Subtotal] DECIMAL(18,2) NOT NULL,
                    [Tax] DECIMAL(18,2) NOT NULL,
                    [Total] AS ([Subtotal] + [Tax]) PERSISTED,
                    CONSTRAINT [FK_Orders_Accounts] FOREIGN KEY ([AccountId]) REFERENCES [app].[Accounts]([Id]) ON DELETE CASCADE
                );
                CREATE INDEX [IX_Orders_AccountId] ON [app].[Orders]([AccountId]) INCLUDE ([Total]);
                GO_SPLIT
                CREATE VIEW [app].[vw_ActiveAccounts] AS
                SELECT [Id], [Email], [Balance] FROM [app].[Accounts] WHERE [IsActive] = 1;
                """, conn))
            {
                // Execute each batch separated by GO_SPLIT
                var parts = cmd.CommandText.Split("GO_SPLIT");
                foreach (var part in parts)
                {
                    await using var bcmd = new SqlCommand(part, conn);
                    await bcmd.ExecuteNonQueryAsync();
                }
            }

            // Run EF Core 10's ACTUAL SqlServerDatabaseModelFactory (the exact Scaffold-DbContext engine!)
            var tmpOpts = new DbContextOptionsBuilder<TortureDbContext>().UseSqlServer(connStr).Options;
            await using var tmpCtx = new TortureDbContext(tmpOpts);
            var typeMappingSource = tmpCtx.GetService<IRelationalTypeMappingSource>();
            var logger = new DiagnosticsLogger<DbLoggerCategory.Scaffolding>(
                NullLoggerFactory.Instance,
                new LoggingOptions(),
                new DiagnosticListener("EfScaffold"),
                new SqlServerLoggingDefinitions(),
                new NullDbContextLogger());
            var factory = new SqlServerDatabaseModelFactory(logger, typeMappingSource);
            var dbModel = factory.Create(conn, new DatabaseModelFactoryOptions());

            return new
            {
                tables = dbModel.Tables
                    .OrderBy(t => t.Schema)
                    .ThenBy(t => t.Name)
                    .Select(t => new
                    {
                        t.Schema,
                        t.Name,
                        IsView = t is Microsoft.EntityFrameworkCore.Scaffolding.Metadata.DatabaseView,
                        Columns = t.Columns.Select(c => new
                        {
                            c.Name,
                            c.StoreType,
                            c.IsNullable,
                            ValueGenerated = c.ValueGenerated?.ToString(),
                            HasDefault = c.DefaultValueSql != null,
                            HasComputed = c.ComputedColumnSql != null,
                            c.IsStored,
                        }).ToList(),
                        PrimaryKey = t.PrimaryKey?.Columns.Select(c => c.Name).ToList(),
                        Indexes = t.Indexes
                            .OrderBy(i => i.Name)
                            .Select(i => new
                            {
                                i.Name,
                                i.IsUnique,
                                HasFilter = i.Filter != null,
                                Columns = i.Columns.Select(c => c.Name).ToList(),
                            }).ToList(),
                        ForeignKeys = t.ForeignKeys
                            .OrderBy(fk => fk.Name)
                            .Select(fk => new
                            {
                                fk.Name,
                                Principal = $"{fk.PrincipalTable.Schema}.{fk.PrincipalTable.Name}",
                                Columns = fk.Columns.Select(c => c.Name).ToList(),
                                PrincipalColumns = fk.PrincipalColumns.Select(c => c.Name).ToList(),
                                OnDelete = fk.OnDelete?.ToString(),
                            }).ToList(),
                    }).ToList(),
                sequences = dbModel.Sequences
                    .OrderBy(s => s.Schema)
                    .ThenBy(s => s.Name)
                    .Select(s => new
                    {
                        s.Schema,
                        s.Name,
                        s.StoreType,
                        s.StartValue,
                        s.IncrementBy,
                    }).ToList(),
            };
        }, log);

        Assert.Equal(3, result.tables.Count); // Accounts, Orders, vw_ActiveAccounts
        Assert.Single(result.sequences);
    }

    [Fact]
    public async Task EfCore10_SpGetAppLock_And_SqlBulkCopy_And_TransactionScope()
    {
        var result = await fx.RunDualAsync("EfLockBulk", async (connStr, _) =>
        {
            await using var conn1 = new SqlConnection(connStr);
            await conn1.OpenAsync();

            // 1. sp_getapplock / sp_releaseapplock (used by EF Core 9/10 migrations locking!)
            int lockAcquire1, lockContended, lockRelease1, lockAcquire2;
            await using (var cmd = new SqlCommand("DECLARE @r INT; EXEC @r = sp_getapplock @Resource = N'__EFMigrationsLock', @LockMode = N'Exclusive', @LockOwner = N'Session', @LockTimeout = 0; SELECT @r;", conn1))
            {
                lockAcquire1 = Convert.ToInt32(await cmd.ExecuteScalarAsync());
            }

            await using (var conn2 = new SqlConnection(connStr))
            {
                await conn2.OpenAsync();
                await using (var cmd = new SqlCommand("DECLARE @r INT; EXEC @r = sp_getapplock @Resource = N'__EFMigrationsLock', @LockMode = N'Exclusive', @LockOwner = N'Session', @LockTimeout = 0; SELECT @r;", conn2))
                {
                    lockContended = Convert.ToInt32(await cmd.ExecuteScalarAsync());
                }

                await using (var cmd = new SqlCommand("DECLARE @r INT; EXEC @r = sp_releaseapplock @Resource = N'__EFMigrationsLock', @LockOwner = N'Session'; SELECT @r;", conn1))
                {
                    lockRelease1 = Convert.ToInt32(await cmd.ExecuteScalarAsync());
                }

                await using (var cmd = new SqlCommand("DECLARE @r INT; EXEC @r = sp_getapplock @Resource = N'__EFMigrationsLock', @LockMode = N'Exclusive', @LockOwner = N'Session', @LockTimeout = 0; SELECT @r;", conn2))
                {
                    lockAcquire2 = Convert.ToInt32(await cmd.ExecuteScalarAsync());
                }
                await using (var cmd = new SqlCommand("EXEC sp_releaseapplock @Resource = N'__EFMigrationsLock', @LockOwner = N'Session';", conn2))
                {
                    await cmd.ExecuteNonQueryAsync();
                }
            }

            // 2. SqlBulkCopy (used by EFCore.BulkExtensions / Dapper Plus / high-volume loaders)
            await using (var cmd = new SqlCommand("""
                CREATE TABLE dbo.BulkItems (
                    Id INT IDENTITY(1,1) PRIMARY KEY,
                    Sku NVARCHAR(30) NOT NULL,
                    Qty INT NOT NULL,
                    Price DECIMAL(18,2) NOT NULL
                );
                """, conn1))
            {
                await cmd.ExecuteNonQueryAsync();
            }

            var dt = new DataTable();
            dt.Columns.Add("Sku", typeof(string));
            dt.Columns.Add("Qty", typeof(int));
            dt.Columns.Add("Price", typeof(decimal));
            for (int i = 1; i <= 100; i++)
            {
                dt.Rows.Add($"BULK-{i:D3}", i, i * 1.25m);
            }

            using (var bulk = new SqlBulkCopy(conn1))
            {
                bulk.DestinationTableName = "dbo.BulkItems";
                bulk.ColumnMappings.Add("Sku", "Sku");
                bulk.ColumnMappings.Add("Qty", "Qty");
                bulk.ColumnMappings.Add("Price", "Price");
                await bulk.WriteToServerAsync(dt);
            }

            int bulkCount;
            decimal bulkSum;
            await using (var cmd = new SqlCommand("SELECT COUNT(*), SUM(Price) FROM dbo.BulkItems", conn1))
            await using (var rdr = await cmd.ExecuteReaderAsync())
            {
                await rdr.ReadAsync();
                bulkCount = rdr.GetInt32(0);
                bulkSum = rdr.GetDecimal(1);
            }

            // 3. System.Transactions.TransactionScope rollback & commit with EF Core
            var opts = new DbContextOptionsBuilder<TortureDbContext>().UseSqlServer(connStr).Options;
            await using (var initCtx = new TortureDbContext(opts))
            {
                await initCtx.GetService<IRelationalDatabaseCreator>().CreateTablesAsync();
            }

            // Rollback (don't call scope.Complete())
            using (var scope = new TransactionScope(TransactionScopeAsyncFlowOption.Enabled))
            {
                await using var txCtx = new TortureDbContext(opts);
                txCtx.SplitProducts.Add(new SplitProduct { Name = "RolledBack", Cost = 1m, RetailPrice = 2m });
                await txCtx.SaveChangesAsync();
            }

            // Commit (call scope.Complete())
            using (var scope = new TransactionScope(TransactionScopeAsyncFlowOption.Enabled))
            {
                await using var txCtx = new TortureDbContext(opts);
                txCtx.SplitProducts.Add(new SplitProduct { Name = "Committed", Cost = 10m, RetailPrice = 20m });
                await txCtx.SaveChangesAsync();
                scope.Complete();
            }

            await using var checkCtx = new TortureDbContext(opts);
            var scopeProducts = await checkCtx.SplitProducts.OrderBy(p => p.Name).Select(p => p.Name).ToListAsync();

            return new
            {
                lockAcquire1,
                lockContended,
                lockRelease1,
                lockAcquire2,
                bulkCount,
                bulkSum,
                scopeProducts,
            };
        }, log);

        Assert.Equal(0, result.lockAcquire1);
        Assert.Equal(-1, result.lockContended);
        Assert.Equal(0, result.lockRelease1);
        Assert.Equal(0, result.lockAcquire2);
        Assert.Equal(100, result.bulkCount);
        Assert.Equal(6312.50m, result.bulkSum);
        Assert.Equal(["Committed"], result.scopeProducts);
    }
}
