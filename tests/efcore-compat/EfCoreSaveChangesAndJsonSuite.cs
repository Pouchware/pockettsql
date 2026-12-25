using System.ComponentModel.DataAnnotations;
using Microsoft.EntityFrameworkCore;
using Xunit;
using Xunit.Abstractions;

namespace EfCoreCompat;

public enum AccountStatus
{
    Pending = 0,
    Active = 1,
    Suspended = 2,
}

public sealed class BillingAddress
{
    public string Street { get; set; } = "";
    public string City { get; set; } = "";
    public string PostalCode { get; set; } = "";
}

public sealed class GeoPoint
{
    public double Lat { get; set; }
    public double Lng { get; set; }
}

public sealed class UserPreferences
{
    public string Theme { get; set; } = "light";
    public int PageSize { get; set; } = 25;
    public bool BetaEnabled { get; set; }
}

public sealed class JsonTagEntry
{
    public string Key { get; set; } = "";
    public int Score { get; set; }
}

public sealed class LedgerAccount
{
    public int Id { get; set; }
    public Guid ExternalId { get; set; }
    public string Code { get; set; } = "";
    public decimal Balance { get; set; }
    public decimal Rate { get; set; }
    public DateTime CreatedUtc { get; set; }
    public DateTimeOffset LastAudited { get; set; }
    public DateOnly EffectiveDate { get; set; }
    public TimeOnly CutoffTime { get; set; }
    public AccountStatus StatusInt { get; set; }
    public AccountStatus StatusStr { get; set; }
    public byte[] Payload { get; set; } = [];
    [Timestamp]
    public byte[] RowVersion { get; set; } = [];
    [ConcurrencyCheck]
    public string ConcurrencyStamp { get; set; } = "v1";

    public BillingAddress Billing { get; set; } = new();
    public GeoPoint Location { get; set; } = new();
    public UserPreferences Prefs { get; set; } = new();
    public List<JsonTagEntry> Tags { get; set; } = [];
    public List<LedgerEntry> Entries { get; set; } = [];
}

public sealed class LedgerEntry
{
    public long Id { get; set; }
    public int? AccountId { get; set; }
    public decimal Amount { get; set; }
    public string Memo { get; set; } = "";
    public LedgerAccount? Account { get; set; }
}

public sealed class SaveChangesDbContext(DbContextOptions<SaveChangesDbContext> options) : DbContext(options)
{
    public DbSet<LedgerAccount> Accounts => Set<LedgerAccount>();
    public DbSet<LedgerEntry> Entries => Set<LedgerEntry>();

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.Entity<LedgerAccount>(b =>
        {
            b.ToTable("LedgerAccounts");
            b.HasKey(x => x.Id);
            b.Property(x => x.ExternalId).HasDefaultValueSql("NEWID()");
            b.Property(x => x.Code).HasMaxLength(40).IsRequired();
            b.HasIndex(x => x.Code).IsUnique();
            b.Property(x => x.Balance).HasPrecision(18, 2);
            b.Property(x => x.Rate).HasPrecision(18, 6);
            b.Property(x => x.StatusStr).HasConversion<string>().HasMaxLength(20);
            b.Property(x => x.RowVersion).IsRowVersion();
            b.Property(x => x.ConcurrencyStamp).HasMaxLength(40).IsConcurrencyToken();

            // Owned table-splitting type
            b.OwnsOne(x => x.Billing, nb =>
            {
                nb.Property(p => p.Street).HasMaxLength(120);
                nb.Property(p => p.City).HasMaxLength(80);
                nb.Property(p => p.PostalCode).HasMaxLength(20);
            });

            // EF Core 8/9/10 ComplexProperty
            b.ComplexProperty(x => x.Location);

            // JSON columns (OwnsOne + OwnsMany ToJson)
            b.OwnsOne(x => x.Prefs, nb => nb.ToJson());
            b.OwnsMany(x => x.Tags, nb => nb.ToJson());
        });

        modelBuilder.Entity<LedgerEntry>(b =>
        {
            b.ToTable("LedgerEntries");
            b.HasKey(x => x.Id);
            b.Property(x => x.Amount).HasPrecision(18, 2);
            b.Property(x => x.Memo).HasMaxLength(150).IsRequired();
            b.HasOne(x => x.Account)
                .WithMany(a => a.Entries)
                .HasForeignKey(x => x.AccountId)
                .OnDelete(DeleteBehavior.SetNull);
        });
    }
}

[Collection("OrmCompat")]
public sealed class EfCoreSaveChangesAndJsonSuite(OrmServerFixture fx, ITestOutputHelper log)
{
    private static LedgerAccount MakeAccount(int idx, string theme = "dark", int score = 10) => new()
    {
        Code = $"ACC-{idx:D3}",
        Balance = 100.00m + idx * 12.34m,
        Rate = 0.012345m + idx * 0.000111m,
        CreatedUtc = new DateTime(2026, 3, 1, 10, 20, 30, DateTimeKind.Utc).AddMinutes(idx),
        LastAudited = new DateTimeOffset(2026, 3, 1, 13, 20, 30, TimeSpan.FromHours(3)).AddHours(idx),
        EffectiveDate = new DateOnly(2026, 3, 1).AddDays(idx),
        CutoffTime = new TimeOnly(17, 30, 0).AddMinutes(idx),
        StatusInt = (AccountStatus)(idx % 3),
        StatusStr = (AccountStatus)(idx % 3),
        Payload = [(byte)idx, 0xAA, 0x00, 0xFF],
        ConcurrencyStamp = $"stamp-{idx}",
        Billing = new BillingAddress { Street = $"{idx} Main St", City = idx % 2 == 0 ? "Istanbul" : "London", PostalCode = $"1000{idx}" },
        Location = new GeoPoint { Lat = 41.0 + idx * 0.01, Lng = 29.0 + idx * 0.01 },
        Prefs = new UserPreferences { Theme = theme, PageSize = 10 + idx * 5, BetaEnabled = idx % 2 == 0 },
        Tags =
        [
            new JsonTagEntry { Key = "primary", Score = score + idx },
            new JsonTagEntry { Key = "secondary", Score = idx * 2 },
        ],
    };

    [Fact]
    public async Task SaveChanges_BatchedMergeInsert_Types_MixedBatch_And_SetNullDelete()
    {
        var result = await fx.RunDualAsync("EfSaveBatch", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<SaveChangesDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new SaveChangesDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            // Batch insert 10 accounts at once -> triggers EF Core SQL Server MERGE ... OUTPUT INSERTED.*
            var batch = Enumerable.Range(1, 10).Select(i => MakeAccount(i)).ToList();
            ctx.Accounts.AddRange(batch);
            await ctx.SaveChangesAsync();

            var ids = batch.Select(a => a.Id).ToList();
            var allGuidsGenerated = batch.All(a => a.ExternalId != Guid.Empty);
            var allRowVersions8Bytes = batch.All(a => a.RowVersion.Length == 8);

            // Attach child LedgerEntries (BIGINT identity)
            ctx.Entries.AddRange(
                new LedgerEntry { AccountId = batch[0].Id, Amount = 50.25m, Memo = "Deposit A" },
                new LedgerEntry { AccountId = batch[0].Id, Amount = -10.00m, Memo = "Fee A" },
                new LedgerEntry { AccountId = batch[1].Id, Amount = 200.00m, Memo = "Deposit B" });
            await ctx.SaveChangesAsync();

            // Single SaveChanges doing mixed INSERT + UPDATE + DELETE simultaneously
            batch[1].Balance += 500.00m;
            batch[1].ConcurrencyStamp = "stamp-2-updated";
            batch[2].StatusStr = AccountStatus.Suspended;
            ctx.Accounts.Remove(batch[0]); // SetNull should null out AccountId on its 2 LedgerEntries
            ctx.Accounts.Remove(batch[9]);
            var added11 = MakeAccount(11, theme: "solarized", score: 99);
            ctx.Accounts.Add(added11);
            await ctx.SaveChangesAsync();

            // Read back in fresh context to verify exact round-trip of all CLR/SQL types
            await using var readCtx = new SaveChangesDbContext(opts);
            var acc2 = await readCtx.Accounts.SingleAsync(a => a.Code == "ACC-002");
            var acc11 = await readCtx.Accounts.SingleAsync(a => a.Code == "ACC-011");
            var totalAccounts = await readCtx.Accounts.CountAsync();
            var orphanedEntries = await readCtx.Entries
                .Where(e => e.AccountId == null)
                .OrderBy(e => e.Memo)
                .Select(e => new { e.Memo, e.Amount })
                .ToListAsync();

            return new
            {
                insertedCount = ids.Count,
                idsStrictlyIncreasing = ids.Zip(ids.Skip(1), (a, b) => b > a).All(x => x),
                allGuidsGenerated,
                allRowVersions8Bytes,
                totalAccounts,
                acc2Balance = acc2.Balance,
                acc2Rate = acc2.Rate,
                acc2CreatedUtc = acc2.CreatedUtc.ToString("O"),
                acc2LastAudited = acc2.LastAudited.ToString("O"),
                acc2EffectiveDate = acc2.EffectiveDate.ToString("O"),
                acc2CutoffTime = acc2.CutoffTime.ToString("O"),
                acc2StatusInt = acc2.StatusInt.ToString(),
                acc2StatusStr = acc2.StatusStr.ToString(),
                acc2PayloadHex = Convert.ToHexString(acc2.Payload),
                acc2BillingCity = acc2.Billing.City,
                acc2Lat = acc2.Location.Lat,
                acc2Theme = acc2.Prefs.Theme,
                acc11Theme = acc11.Prefs.Theme,
                acc11Tags = acc11.Tags.Select(t => $"{t.Key}={t.Score}").ToList(),
                orphanedEntries,
            };
        }, log);

        Assert.Equal(10, result.insertedCount);
        Assert.True(result.idsStrictlyIncreasing);
        Assert.True(result.allGuidsGenerated);
        Assert.True(result.allRowVersions8Bytes);
        Assert.Equal(9, result.totalAccounts);
        Assert.Equal(2, result.orphanedEntries.Count);
    }

    [Fact]
    public async Task SaveChanges_Concurrency_RowVersion_And_Token_UpdateAndDelete()
    {
        var result = await fx.RunDualAsync("EfConc", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<SaveChangesDbContext>().UseSqlServer(connStr).Options;
            await using (var seed = new SaveChangesDbContext(opts))
            {
                await seed.Database.EnsureCreatedAsync();
                seed.Accounts.AddRange(MakeAccount(1), MakeAccount(2));
                await seed.SaveChangesAsync();
            }

            // 1. Stale UPDATE hits DbUpdateConcurrencyException
            bool staleUpdateThrew = false;
            await using (var ctxA = new SaveChangesDbContext(opts))
            await using (var ctxB = new SaveChangesDbContext(opts))
            {
                var a = await ctxA.Accounts.SingleAsync(x => x.Code == "ACC-001");
                var b = await ctxB.Accounts.SingleAsync(x => x.Code == "ACC-001");
                var rvBefore = a.RowVersion.ToArray();

                a.Balance = 999.99m;
                await ctxA.SaveChangesAsync();
                Assert.NotEqual(rvBefore, a.RowVersion);

                b.Balance = 111.11m;
                try
                {
                    await ctxB.SaveChangesAsync();
                }
                catch (DbUpdateConcurrencyException)
                {
                    staleUpdateThrew = true;
                }
            }

            // 2. Stale DELETE hits DbUpdateConcurrencyException
            bool staleDeleteThrew = false;
            await using (var ctxA = new SaveChangesDbContext(opts))
            await using (var ctxB = new SaveChangesDbContext(opts))
            {
                var a = await ctxA.Accounts.SingleAsync(x => x.Code == "ACC-002");
                var b = await ctxB.Accounts.SingleAsync(x => x.Code == "ACC-002");

                a.ConcurrencyStamp = "stamp-2-winner";
                await ctxA.SaveChangesAsync();

                ctxB.Accounts.Remove(b);
                try
                {
                    await ctxB.SaveChangesAsync();
                }
                catch (DbUpdateConcurrencyException)
                {
                    staleDeleteThrew = true;
                }
            }

            await using var verify = new SaveChangesDbContext(opts);
            var finalBalances = await verify.Accounts.OrderBy(a => a.Code).Select(a => new { a.Code, a.Balance, a.ConcurrencyStamp }).ToListAsync();

            return new { staleUpdateThrew, staleDeleteThrew, finalBalances };
        }, log);

        Assert.True(result.staleUpdateThrew);
        Assert.True(result.staleDeleteThrew);
        Assert.Equal(2, result.finalBalances.Count);
        Assert.Equal(999.99m, result.finalBalances[0].Balance);
        Assert.Equal("stamp-2-winner", result.finalBalances[1].ConcurrencyStamp);
    }

    [Fact]
    public async Task SaveChanges_JsonColumns_Query_Filter_Modify_And_CollectionOpenJson()
    {
        var result = await fx.RunDualAsync("EfJson", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<SaveChangesDbContext>().UseSqlServer(connStr).Options;
            await using (var seed = new SaveChangesDbContext(opts))
            {
                await seed.Database.EnsureCreatedAsync();
                seed.Accounts.AddRange(
                    MakeAccount(1, theme: "dark", score: 10),
                    MakeAccount(2, theme: "light", score: 50),
                    MakeAccount(3, theme: "dark", score: 80));
                await seed.SaveChangesAsync();
            }

            await using (var ctx = new SaveChangesDbContext(opts))
            {
                // Query inside OwnsOne ToJson (JSON_VALUE)
                var darkCodes = await ctx.Accounts
                    .Where(a => a.Prefs.Theme == "dark" && a.Prefs.PageSize >= 15)
                    .OrderBy(a => a.Code)
                    .Select(a => new { a.Code, a.Prefs.Theme, a.Prefs.PageSize })
                    .ToListAsync();

                // Query inside OwnsMany ToJson (OPENJSON)
                var highScoreCodes = await ctx.Accounts
                    .Where(a => a.Tags.Any(t => t.Score >= 50))
                    .OrderBy(a => a.Code)
                    .Select(a => a.Code)
                    .ToListAsync();

                // Modify JSON object & JSON array via SaveChanges (JSON_MODIFY / JSON update)
                var acc1 = await ctx.Accounts.SingleAsync(a => a.Code == "ACC-001");
                acc1.Prefs.Theme = "midnight";
                acc1.Prefs.BetaEnabled = true;
                acc1.Tags.Add(new JsonTagEntry { Key = "vip", Score = 500 });
                await ctx.SaveChangesAsync();

                // Re-query in fresh context
                await using var check = new SaveChangesDbContext(opts);
                var updated = await check.Accounts
                    .Where(a => a.Prefs.Theme == "midnight")
                    .SingleAsync();
                var vipCodes = await check.Accounts
                    .Where(a => a.Tags.Any(t => t.Key == "vip" && t.Score == 500))
                    .Select(a => a.Code)
                    .ToListAsync();

                return new
                {
                    darkCodes,
                    highScoreCodes,
                    updatedCode = updated.Code,
                    updatedBeta = updated.Prefs.BetaEnabled,
                    updatedTagKeys = updated.Tags.Select(t => $"{t.Key}:{t.Score}").ToList(),
                    vipCodes,
                };
            }
        }, log);

        Assert.Equal(2, result.darkCodes.Count);
        Assert.Equal(["ACC-002", "ACC-003"], result.highScoreCodes);
        Assert.Equal("ACC-001", result.updatedCode);
        Assert.True(result.updatedBeta);
        Assert.Equal(["ACC-001"], result.vipCodes);
    }

    [Fact]
    public async Task Transactions_Savepoints_RollbackToSavepoint_Commit_And_UniqueErrorRecovery()
    {
        var result = await fx.RunDualAsync("EfTxSp", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<SaveChangesDbContext>().UseSqlServer(connStr).Options;
            await using (var seed = new SaveChangesDbContext(opts))
            {
                await seed.Database.EnsureCreatedAsync();
            }

            bool dupThrew = false;
            await using (var ctx = new SaveChangesDbContext(opts))
            {
                await using var tx = await ctx.Database.BeginTransactionAsync();

                ctx.Accounts.Add(MakeAccount(1));
                await ctx.SaveChangesAsync();

                await tx.CreateSavepointAsync("sp_after_1");
                ctx.Accounts.Add(MakeAccount(2));
                await ctx.SaveChangesAsync();

                await tx.CreateSavepointAsync("sp_after_2");
                ctx.Accounts.Add(MakeAccount(3));
                await ctx.SaveChangesAsync();

                // Rollback ACC-003, keeping ACC-001 and ACC-002
                await tx.RollbackToSavepointAsync("sp_after_2");

                // Attempt a unique-key violation inside savepoint, recover via rollback to savepoint
                await tx.CreateSavepointAsync("sp_before_dup");
                try
                {
                    ctx.ChangeTracker.Clear();
                    ctx.Accounts.Add(MakeAccount(1)); // duplicate ACC-001
                    await ctx.SaveChangesAsync();
                }
                catch (DbUpdateException)
                {
                    dupThrew = true;
                    ctx.ChangeTracker.Clear();
                    await tx.RollbackToSavepointAsync("sp_before_dup");
                }

                // Add ACC-004 after recovering and commit
                ctx.Accounts.Add(MakeAccount(4));
                await ctx.SaveChangesAsync();

                await tx.CommitAsync();
            }

            await using var verify = new SaveChangesDbContext(opts);
            var finalCodes = await verify.Accounts.OrderBy(a => a.Code).Select(a => a.Code).ToListAsync();
            return new { dupThrew, finalCodes };
        }, log);

        Assert.True(result.dupThrew);
        Assert.Equal(["ACC-001", "ACC-002", "ACC-004"], result.finalCodes);
    }
}
