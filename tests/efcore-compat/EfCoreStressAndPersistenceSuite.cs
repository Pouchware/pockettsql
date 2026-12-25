using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using Microsoft.Data.SqlClient;
using Microsoft.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore.Diagnostics;
using Microsoft.EntityFrameworkCore.Diagnostics.Internal;
using Microsoft.EntityFrameworkCore.Infrastructure;
using Microsoft.EntityFrameworkCore.Migrations;
using Microsoft.EntityFrameworkCore.Scaffolding;
using Microsoft.EntityFrameworkCore.SqlServer.Diagnostics.Internal;
using Microsoft.EntityFrameworkCore.SqlServer.Scaffolding.Internal;
using Microsoft.EntityFrameworkCore.Storage;
using Microsoft.Extensions.Logging.Abstractions;
using Xunit;
using Xunit.Abstractions;

#pragma warning disable EF1001

namespace EfCoreCompat;

public sealed class StressDbContext(DbContextOptions<StressDbContext> options) : DbContext(options)
{
    public DbSet<EventStamp> EventStamps => Set<EventStamp>();
    public DbSet<CounterRow> Counters => Set<CounterRow>();
    public DbSet<FixedCharRow> FixedChars => Set<FixedCharRow>();

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.Entity<EventStamp>(b =>
        {
            b.ToTable("EventStamps");
            b.HasKey(x => x.Id);
            b.Property(x => x.Label).HasMaxLength(40).IsRequired();
            b.Property(x => x.OccurredAt).HasColumnType("datetimeoffset(7)");
            b.HasIndex(x => x.OccurredAt);
        });

        modelBuilder.Entity<CounterRow>(b =>
        {
            b.ToTable("Counters");
            b.HasKey(x => x.Id);
            b.Property(x => x.Name).HasMaxLength(40).IsRequired();
            b.Property(x => x.RowVersion).IsRowVersion();
        });

        modelBuilder.Entity<FixedCharRow>(b =>
        {
            b.ToTable("FixedChars");
            b.HasKey(x => x.Id);
            b.Property(x => x.CodeChar).HasColumnType("char(8)").IsRequired();
            b.Property(x => x.CodeNChar).HasColumnType("nchar(8)").IsRequired();
            b.Property(x => x.MoneyVal).HasColumnType("money");
            b.Property(x => x.SmallMoneyVal).HasColumnType("smallmoney");
            b.Property(x => x.TinyVal).HasColumnType("tinyint");
            b.Property(x => x.SmallVal).HasColumnType("smallint");
            b.Property(x => x.RealVal).HasColumnType("real");
            b.Property(x => x.GuidAsStr).HasConversion(g => g.ToString("D"), s => Guid.Parse(s)).HasColumnType("char(36)");
            b.Property(x => x.BoolAsChar).HasConversion(v => v ? "Y" : "N", s => s == "Y").HasColumnType("char(1)");
        });
    }
}

public sealed class EventStamp
{
    public int Id { get; set; }
    public string Label { get; set; } = "";
    public DateTimeOffset OccurredAt { get; set; }
}

public sealed class CounterRow
{
    public int Id { get; set; }
    public string Name { get; set; } = "";
    public int Value { get; set; }
    public byte[] RowVersion { get; set; } = [];
}

public sealed class FixedCharRow
{
    public int Id { get; set; }
    public string CodeChar { get; set; } = "";
    public string CodeNChar { get; set; } = "";
    public decimal MoneyVal { get; set; }
    public decimal SmallMoneyVal { get; set; }
    public byte TinyVal { get; set; }
    public short SmallVal { get; set; }
    public float RealVal { get; set; }
    public Guid GuidAsStr { get; set; }
    public bool BoolAsChar { get; set; }
}

public sealed class DropCommentMigDbContext(DbContextOptions<DropCommentMigDbContext> options) : DbContext(options);

[DbContext(typeof(DropCommentMigDbContext))]
[Migration("20260401000001_AddComment")]
public sealed class DropCommentMig01 : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.CreateTable(
            name: "Commented",
            comment: "Initial table comment",
            columns: t => new
            {
                Id = t.Column<int>(nullable: false).Annotation("SqlServer:Identity", "1, 1"),
                Name = t.Column<string>(maxLength: 50, nullable: false, comment: "Initial col comment"),
            },
            constraints: t => t.PrimaryKey("PK_Commented", x => x.Id));
    }

    protected override void Down(MigrationBuilder mb) => mb.DropTable("Commented");
}

[DbContext(typeof(DropCommentMigDbContext))]
[Migration("20260402000002_DropComment")]
public sealed class DropCommentMig02 : Migration
{
    protected override void Up(MigrationBuilder mb)
    {
        mb.AlterTable(name: "Commented", comment: null, oldComment: "Initial table comment");
        mb.AlterColumn<string>(
            name: "Name",
            table: "Commented",
            maxLength: 50,
            nullable: false,
            comment: null,
            oldClrType: typeof(string),
            oldMaxLength: 50,
            oldComment: "Initial col comment");
    }

    protected override void Down(MigrationBuilder mb)
    {
        mb.AlterTable(name: "Commented", comment: "Initial table comment", oldComment: null);
        mb.AlterColumn<string>(
            name: "Name",
            table: "Commented",
            maxLength: 50,
            nullable: false,
            comment: "Initial col comment",
            oldClrType: typeof(string),
            oldMaxLength: 50,
            oldComment: null);
    }
}

[Collection("OrmCompat")]
public sealed class EfCoreStressAndPersistenceSuite(OrmServerFixture fx, ITestOutputHelper log)
{
    [Fact]
    public async Task Stress_DateTimeOffset_MultiTimezone_Ordering_Filtering_And_FixedTypes_ValueConverters()
    {
        var result = await fx.RunDualAsync("EfDtoTypes", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<StressDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new StressDbContext(opts);
            await ctx.Database.EnsureCreatedAsync();

            // Chronological order by UTC instant:
            //   1. "First_TR"  : 2026-06-15 10:00:00 +03:00  == 07:00:00 UTC
            //   2. "Second_UTC": 2026-06-15 08:00:00 +00:00  == 08:00:00 UTC
            //   3. "Third_EDT" : 2026-06-15 05:00:00 -04:00  == 09:00:00 UTC
            //   4. "Fourth_JST": 2026-06-15 19:30:00 +09:00  == 10:30:00 UTC
            // Notice lexical order of local wall time is completely different (05:00 < 08:00 < 10:00 < 19:30)!
            ctx.EventStamps.AddRange(
                new EventStamp { Label = "Third_EDT", OccurredAt = new DateTimeOffset(2026, 6, 15, 5, 0, 0, TimeSpan.FromHours(-4)) },
                new EventStamp { Label = "First_TR", OccurredAt = new DateTimeOffset(2026, 6, 15, 10, 0, 0, TimeSpan.FromHours(3)) },
                new EventStamp { Label = "Fourth_JST", OccurredAt = new DateTimeOffset(2026, 6, 15, 19, 30, 0, TimeSpan.FromHours(9)) },
                new EventStamp { Label = "Second_UTC", OccurredAt = new DateTimeOffset(2026, 6, 15, 8, 0, 0, TimeSpan.Zero) });

            var g1 = Guid.Parse("12345678-1234-1234-1234-123456789abc");
            ctx.FixedChars.Add(new FixedCharRow
            {
                CodeChar = "ABC",
                CodeNChar = "TÜRK",
                MoneyVal = 123456.7890m,
                SmallMoneyVal = -987.6543m,
                TinyVal = 250,
                SmallVal = -12345,
                RealVal = 3.5f,
                GuidAsStr = g1,
                BoolAsChar = true,
            });
            await ctx.SaveChangesAsync();

            await using var r = new StressDbContext(opts);
            var orderedAsc = await r.EventStamps.OrderBy(e => e.OccurredAt).Select(e => e.Label).ToListAsync();
            var orderedDesc = await r.EventStamps.OrderByDescending(e => e.OccurredAt).Select(e => e.Label).ToListAsync();

            // Filter by a cutoff in yet another timezone: 2026-06-15 10:30:00 +02:00 == 08:30:00 UTC
            // Should match Third_EDT (09:00 UTC) and Fourth_JST (10:30 UTC), NOT First_TR (07:00 UTC) or Second_UTC (08:00 UTC)!
            var cutoff = new DateTimeOffset(2026, 6, 15, 10, 30, 0, TimeSpan.FromHours(2));
            var afterCutoff = await r.EventStamps
                .Where(e => e.OccurredAt > cutoff)
                .OrderBy(e => e.OccurredAt)
                .Select(e => e.Label)
                .ToListAsync();

            var minAt = await r.EventStamps.MinAsync(e => e.OccurredAt);
            var maxAt = await r.EventStamps.MaxAsync(e => e.OccurredAt);

            var fixedRow = await r.FixedChars.SingleAsync();
            // SQL Server trailing-space comparison on CHAR(8): 'ABC' == 'ABC     '
            var matchedChar = await r.FixedChars.Where(x => x.CodeChar == "ABC").CountAsync();
            var matchedBoolConv = await r.FixedChars.Where(x => x.BoolAsChar).CountAsync();

            return new
            {
                orderedAsc,
                orderedDesc,
                afterCutoff,
                minUtc = minAt.ToUniversalTime().ToString("O"),
                maxUtc = maxAt.ToUniversalTime().ToString("O"),
                codeChar = fixedRow.CodeChar,
                codeNChar = fixedRow.CodeNChar,
                fixedRow.MoneyVal,
                fixedRow.SmallMoneyVal,
                fixedRow.TinyVal,
                fixedRow.SmallVal,
                fixedRow.RealVal,
                fixedRow.GuidAsStr,
                fixedRow.BoolAsChar,
                matchedChar,
                matchedBoolConv,
            };
        }, log);

        Assert.Equal(["First_TR", "Second_UTC", "Third_EDT", "Fourth_JST"], result.orderedAsc);
        Assert.Equal(["Fourth_JST", "Third_EDT", "Second_UTC", "First_TR"], result.orderedDesc);
        Assert.Equal(["Third_EDT", "Fourth_JST"], result.afterCutoff);
        Assert.Equal(1, result.matchedChar);
        Assert.Equal(1, result.matchedBoolConv);
    }

    [Fact]
    public async Task Stress_DropExtendedPropertyComment_And_OrmInformationSchemaIntrospection()
    {
        var result = await fx.RunDualAsync("EfInfoDrop", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<DropCommentMigDbContext>().UseSqlServer(connStr).Options;
            await using var ctx = new DropCommentMigDbContext(opts);
            var migrator = ctx.GetService<IMigrator>();

            await migrator.MigrateAsync("20260401000001_AddComment");
            var commentsBefore = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM sys.extended_properties WHERE major_id = OBJECT_ID(N'dbo.Commented')")
                .SingleAsync();

            // Apply migration 2 -> calls sp_dropextendedproperty for both table and column!
            await ctx.Database.MigrateAsync();
            var commentsAfter = await ctx.Database
                .SqlQueryRaw<int>("SELECT COUNT(*) AS [Value] FROM sys.extended_properties WHERE major_id = OBJECT_ID(N'dbo.Commented')")
                .SingleAsync();

            // Create full schema objects and run standard ORM INFORMATION_SCHEMA + sys.* introspection queries
            await using var conn = new SqlConnection(connStr);
            await conn.OpenAsync();
            await using (var cmd = new SqlCommand("""
                CREATE TABLE dbo.IntroParent (
                    Id INT IDENTITY(1,1) CONSTRAINT PK_IntroParent PRIMARY KEY,
                    Code VARCHAR(20) NOT NULL CONSTRAINT UQ_IntroParent_Code UNIQUE
                );
                CREATE TABLE dbo.IntroChild (
                    Id INT IDENTITY(1,1) CONSTRAINT PK_IntroChild PRIMARY KEY,
                    ParentId INT NOT NULL CONSTRAINT FK_IntroChild_Parent FOREIGN KEY REFERENCES dbo.IntroParent(Id) ON DELETE CASCADE
                );
                CREATE TYPE dbo.IntroTvp AS TABLE (Id INT NOT NULL, Name NVARCHAR(50) NULL);
                """, conn))
            {
                await cmd.ExecuteNonQueryAsync();
            }
            await using (var cmd = new SqlCommand("CREATE VIEW dbo.vw_Intro AS SELECT Id, Code FROM dbo.IntroParent;", conn))
            {
                await cmd.ExecuteNonQueryAsync();
            }
            await using (var cmd = new SqlCommand("CREATE PROCEDURE dbo.usp_Intro AS BEGIN SELECT 1 AS Ok; END;", conn))
            {
                await cmd.ExecuteNonQueryAsync();
            }

            async Task<List<string>> QueryLinesAsync(string sql)
            {
                var lines = new List<string>();
                await using var cmd = new SqlCommand(sql, conn);
                await using var rdr = await cmd.ExecuteReaderAsync();
                while (await rdr.ReadAsync())
                {
                    var vals = Enumerable.Range(0, rdr.FieldCount).Select(i => rdr.IsDBNull(i) ? "<NULL>" : Convert.ToString(rdr.GetValue(i)) ?? "");
                    lines.Add(string.Join("|", vals));
                }
                return lines;
            }

            var tableConstraints = await QueryLinesAsync("""
                SELECT TABLE_NAME, CONSTRAINT_NAME, CONSTRAINT_TYPE
                FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS
                WHERE TABLE_NAME IN ('IntroParent', 'IntroChild')
                ORDER BY TABLE_NAME, CONSTRAINT_NAME
                """);

            var keyColUsage = await QueryLinesAsync("""
                SELECT TABLE_NAME, CONSTRAINT_NAME, COLUMN_NAME, ORDINAL_POSITION
                FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE
                WHERE TABLE_NAME IN ('IntroParent', 'IntroChild')
                ORDER BY TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION
                """);

            var refConstraints = await QueryLinesAsync("""
                SELECT CONSTRAINT_NAME, UNIQUE_CONSTRAINT_NAME, UPDATE_RULE, DELETE_RULE
                FROM INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS
                WHERE CONSTRAINT_NAME = 'FK_IntroChild_Parent'
                """);

            var infoViews = await QueryLinesAsync("""
                SELECT TABLE_SCHEMA, TABLE_NAME
                FROM INFORMATION_SCHEMA.VIEWS
                WHERE TABLE_NAME = 'vw_Intro'
                """);

            var infoRoutines = await QueryLinesAsync("""
                SELECT ROUTINE_SCHEMA, ROUTINE_NAME, ROUTINE_TYPE
                FROM INFORMATION_SCHEMA.ROUTINES
                WHERE ROUTINE_NAME = 'usp_Intro'
                """);

            var tableTypes = await QueryLinesAsync("""
                SELECT name, is_table_type, is_user_defined
                FROM sys.types
                WHERE name = 'IntroTvp'
                """);

            return new
            {
                commentsBefore,
                commentsAfter,
                tableConstraints,
                keyColUsage,
                refConstraints,
                infoViews,
                infoRoutines,
                tableTypes,
            };
        }, log);

        Assert.Equal(2, result.commentsBefore);
        Assert.Equal(0, result.commentsAfter);
        Assert.NotEmpty(result.tableConstraints);
        Assert.NotEmpty(result.refConstraints);
        Assert.Single(result.infoViews);
        Assert.Single(result.infoRoutines);
        Assert.Single(result.tableTypes);
    }

    [Fact]
    public async Task Stress_ConcurrentEfCoreWriters_OptimisticConcurrencyRetryLoop()
    {
        var result = await fx.RunDualAsync("EfConcLoop", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<StressDbContext>()
                .UseSqlServer(connStr, s => s.EnableRetryOnFailure(maxRetryCount: 3))
                .Options;

            await using (var init = new StressDbContext(opts))
            {
                await init.Database.EnsureCreatedAsync();
                init.Counters.Add(new CounterRow { Name = "global", Value = 0 });
                await init.SaveChangesAsync();
            }

            // 8 concurrent tasks each incrementing the same RowVersion-protected row 3 times (24 total increments)
            const int workers = 8;
            const int incrementsPerWorker = 3;
            int conflictRetries = 0;

            var tasks = Enumerable.Range(0, workers).Select(async _ =>
            {
                for (int step = 0; step < incrementsPerWorker; step++)
                {
                    while (true)
                    {
                        await using var ctx = new StressDbContext(opts);
                        var row = await ctx.Counters.SingleAsync(c => c.Name == "global");
                        row.Value += 1;
                        try
                        {
                            await ctx.SaveChangesAsync();
                            break;
                        }
                        catch (DbUpdateConcurrencyException)
                        {
                            Interlocked.Increment(ref conflictRetries);
                        }
                    }
                }
            });

            await Task.WhenAll(tasks);

            await using var verify = new StressDbContext(opts);
            var finalValue = await verify.Counters.Where(c => c.Name == "global").Select(c => c.Value).SingleAsync();
            return new { finalValue };
        }, log);

        Assert.Equal(24, result.finalValue);
    }

    [Fact]
    public async Task Persistence_DiskRestart_Migrations_Schema_Sequences_Scaffolding_SurviveRestart()
    {
        var tempDir = Path.Combine(Path.GetTempPath(), $"pockettsql-ef-restart-{Guid.NewGuid():N}");
        Directory.CreateDirectory(tempDir);
        try
        {
            const string dbName = "RestartPersistDb";
            string beforeRestartScaffoldJson;
            int seqBeforeRestart;

            // Phase 1: Start server on disk, run real EF Core migrations + seed data + inspect scaffolded model
            await using (var server1 = await StartDedicatedDiskServerAsync(tempDir))
            {
                await using (var master = new SqlConnection(server1.ConnectionString("master")))
                {
                    await master.OpenAsync();
                    await using var cmd = new SqlCommand($"CREATE DATABASE [{dbName}]", master);
                    await cmd.ExecuteNonQueryAsync();
                }

                var opts = new DbContextOptionsBuilder<RealMigrationsDbContext>()
                    .UseSqlServer(server1.ConnectionString(dbName), s => s.MigrationsHistoryTable("__EFMigrationsHistory", "shop"))
                    .Options;

                await using (var ctx = new RealMigrationsDbContext(opts))
                {
                    await ctx.Database.MigrateAsync();
                    await ctx.Database.ExecuteSqlRawAsync(
                        "INSERT INTO [shop].[Products] ([CategoryId], [Name]) VALUES (2, N'Persisted Item');");
                    seqBeforeRestart = (await ctx.Database
                        .SqlQueryRaw<int>("SELECT NEXT VALUE FOR [shop].[SkuSeq] AS [Value]")
                        .ToListAsync()).Single();
                }

                await using (var conn = new SqlConnection(server1.ConnectionString(dbName)))
                {
                    await conn.OpenAsync();
                    beforeRestartScaffoldJson = ScaffoldSummaryJson(conn, server1.ConnectionString(dbName));
                }
            }

            // Phase 2: Start a brand-new server process against the SAME --data-dir!
            await using (var server2 = await StartDedicatedDiskServerAsync(tempDir))
            {
                var opts = new DbContextOptionsBuilder<RealMigrationsDbContext>()
                    .UseSqlServer(server2.ConnectionString(dbName), s => s.MigrationsHistoryTable("__EFMigrationsHistory", "shop"))
                    .Options;

                await using (var ctx = new RealMigrationsDbContext(opts))
                {
                    var applied = (await ctx.Database.GetAppliedMigrationsAsync()).ToList();
                    var pending = (await ctx.Database.GetPendingMigrationsAsync()).ToList();
                    Assert.Equal(3, applied.Count);
                    Assert.Empty(pending);

                    // Calling MigrateAsync again must be a clean no-op
                    await ctx.Database.MigrateAsync();

                    var names = await ctx.Database
                        .SqlQueryRaw<string>("SELECT [Name] AS [Value] FROM [shop].[Products] ORDER BY [Id]")
                        .ToListAsync();
                    Assert.Equal(["Database Internals", "Persisted Item"], names);

                    // Sequence must continue strictly above pre-restart value
                    var seqAfterRestart = (await ctx.Database
                        .SqlQueryRaw<int>("SELECT NEXT VALUE FOR [shop].[SkuSeq] AS [Value]")
                        .ToListAsync()).Single();
                    Assert.True(seqAfterRestart > seqBeforeRestart, $"Expected {seqAfterRestart} > {seqBeforeRestart}");
                }

                await using (var conn = new SqlConnection(server2.ConnectionString(dbName)))
                {
                    await conn.OpenAsync();
                    var afterRestartScaffoldJson = ScaffoldSummaryJson(conn, server2.ConnectionString(dbName));
                    Assert.Equal(beforeRestartScaffoldJson, afterRestartScaffoldJson);
                }
            }
        }
        finally
        {
            try { Directory.Delete(tempDir, recursive: true); } catch { /* best effort */ }
        }
    }

    private static string ScaffoldSummaryJson(SqlConnection conn, string connStr)
    {
        var tmpOpts = new DbContextOptionsBuilder<TortureDbContext>().UseSqlServer(connStr).Options;
        using var tmpCtx = new TortureDbContext(tmpOpts);
        var typeMappingSource = tmpCtx.GetService<IRelationalTypeMappingSource>();
        var logger = new DiagnosticsLogger<DbLoggerCategory.Scaffolding>(
            NullLoggerFactory.Instance,
            new LoggingOptions(),
            new DiagnosticListener("RestartScaffold"),
            new SqlServerLoggingDefinitions(),
            new NullDbContextLogger());
        var factory = new SqlServerDatabaseModelFactory(logger, typeMappingSource);
        var model = factory.Create(conn, new DatabaseModelFactoryOptions());
        return System.Text.Json.JsonSerializer.Serialize(new
        {
            tables = model.Tables.OrderBy(t => t.Schema).ThenBy(t => t.Name).Select(t => new
            {
                t.Schema,
                t.Name,
                cols = t.Columns.Select(c => $"{c.Name}:{c.StoreType}:{c.IsNullable}:{c.DefaultValueSql != null}").ToList(),
                pk = t.PrimaryKey?.Columns.Select(c => c.Name).ToList(),
                fks = t.ForeignKeys.OrderBy(f => f.Name).Select(f => f.Name).ToList(),
                idxs = t.Indexes.OrderBy(i => i.Name).Select(i => i.Name).ToList(),
            }).ToList(),
            seqs = model.Sequences.OrderBy(s => s.Name).Select(s => $"{s.Schema}.{s.Name}:{s.StartValue}:{s.IncrementBy}").ToList(),
        });
    }

    private static async Task<DedicatedServer> StartDedicatedDiskServerAsync(string dataDir)
    {
        using var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        int port = ((IPEndPoint)listener.LocalEndpoint).Port;
        listener.Stop();

        var repoRoot = OrmServerFixture.FindRepoRoot();
        var binPath = OrmServerFixture.ServerPath(repoRoot);
        var proc = new Process
        {
            StartInfo = new ProcessStartInfo
            {
                FileName = binPath,
                Arguments = $"--host 127.0.0.1 --port {port} --data-dir \"{dataDir}\" --synchronous full",
                WorkingDirectory = repoRoot,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            }
        };
        proc.Start();

        var srv = new DedicatedServer(proc, port);
        var deadline = DateTime.UtcNow.AddSeconds(15);
        while (DateTime.UtcNow < deadline)
        {
            if (proc.HasExited)
            {
                var err = await proc.StandardError.ReadToEndAsync();
                throw new InvalidOperationException($"pockettsql-server exited: {err}");
            }
            try
            {
                await using var conn = new SqlConnection(srv.ConnectionString("master"));
                await conn.OpenAsync();
                return srv;
            }
            catch
            {
                await Task.Delay(100);
            }
        }
        await srv.DisposeAsync();
        throw new TimeoutException($"Timed out starting dedicated disk server on port {port}");
    }

    private sealed class DedicatedServer(Process proc, int port) : IAsyncDisposable
    {
        public string ConnectionString(string db) =>
            $"Server=127.0.0.1,{port};Database={db};User Id=sa;Password=TestPass123!;Encrypt=false;TrustServerCertificate=True;Pooling=false;Connect Timeout=15;";

        public async ValueTask DisposeAsync()
        {
            if (!proc.HasExited)
            {
                try
                {
                    proc.Kill(entireProcessTree: true);
                    await proc.WaitForExitAsync();
                }
                catch { /* best effort */ }
            }
            proc.Dispose();
        }
    }
}
