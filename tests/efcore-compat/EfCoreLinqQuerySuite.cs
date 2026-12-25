using Microsoft.EntityFrameworkCore;
using Xunit;
using Xunit.Abstractions;

namespace EfCoreCompat;

public sealed class LinqDbContext(DbContextOptions<LinqDbContext> options) : DbContext(options)
{
    public DbSet<Department> Departments => Set<Department>();
    public DbSet<Employee> Employees => Set<Employee>();
    public DbSet<Project> Projects => Set<Project>();
    public DbSet<WorkLog> WorkLogs => Set<WorkLog>();
    public DbSet<Tag> Tags => Set<Tag>();

    // Inheritance models: TPH, TPT, TPC
    public DbSet<Notification> Notifications => Set<Notification>();
    public DbSet<VehicleTpt> VehiclesTpt => Set<VehicleTpt>();
    public DbSet<AssetTpc> AssetsTpc => Set<AssetTpc>();

    protected override void OnModelCreating(ModelBuilder modelBuilder)
    {
        modelBuilder.Entity<Department>(b =>
        {
            b.HasKey(x => x.Id);
            b.Property(x => x.Name).HasMaxLength(100).IsRequired();
            b.Property(x => x.Budget).HasPrecision(18, 2);
            b.HasQueryFilter(x => !x.IsArchived);
        });

        modelBuilder.Entity<Employee>(b =>
        {
            b.HasKey(x => x.Id);
            b.Property(x => x.FullName).HasMaxLength(120).IsRequired();
            b.Property(x => x.Salary).HasPrecision(18, 2);
            b.HasOne(x => x.Department).WithMany(d => d.Employees)
                .HasForeignKey(x => x.DepartmentId)
                .IsRequired(false);
            b.HasMany(x => x.Projects).WithMany(p => p.Employees);
        });

        modelBuilder.Entity<Project>(b =>
        {
            b.HasKey(x => x.Id);
            b.Property(x => x.Code).HasMaxLength(32).IsRequired();
            b.Property(x => x.Title).HasMaxLength(120).IsRequired();
            b.HasMany(x => x.Tags).WithMany(t => t.Projects);
        });

        modelBuilder.Entity<Tag>(b =>
        {
            b.HasKey(x => x.Id);
            b.Property(x => x.Label).HasMaxLength(40).IsRequired();
        });

        modelBuilder.Entity<WorkLog>(b =>
        {
            b.HasKey(x => x.Id);
            b.Property(x => x.Hours).HasPrecision(10, 2);
            b.Property(x => x.Notes).HasMaxLength(200);
            b.HasOne(x => x.Employee).WithMany(e => e.WorkLogs).HasForeignKey(x => x.EmployeeId);
            b.HasOne(x => x.Project).WithMany(p => p.WorkLogs).HasForeignKey(x => x.ProjectId);
        });

        // TPH
        modelBuilder.Entity<Notification>(b =>
        {
            b.ToTable("Notifications");
            b.HasDiscriminator<string>("Channel")
                .HasValue<EmailNotification>("Email")
                .HasValue<SmsNotification>("Sms");
        });

        // TPT
        modelBuilder.Entity<VehicleTpt>().ToTable("VehiclesTpt");
        modelBuilder.Entity<CarTpt>().ToTable("CarsTpt");
        modelBuilder.Entity<TruckTpt>().ToTable("TrucksTpt");

        // TPC
        modelBuilder.Entity<AssetTpc>().UseTpcMappingStrategy();
        modelBuilder.Entity<LaptopAsset>().ToTable("LaptopAssets");
        modelBuilder.Entity<ServerAsset>().ToTable("ServerAssets");
    }
}

public sealed class Department
{
    public int Id { get; set; }
    public string Name { get; set; } = "";
    public decimal Budget { get; set; }
    public bool IsArchived { get; set; }
    public List<Employee> Employees { get; set; } = [];
}

public sealed class Employee
{
    public int Id { get; set; }
    public int? DepartmentId { get; set; }
    public string FullName { get; set; } = "";
    public decimal Salary { get; set; }
    public DateTime HiredAt { get; set; }
    public Guid BadgeId { get; set; }
    public Department? Department { get; set; }
    public List<Project> Projects { get; set; } = [];
    public List<WorkLog> WorkLogs { get; set; } = [];
}

public sealed class Project
{
    public int Id { get; set; }
    public string Code { get; set; } = "";
    public string Title { get; set; } = "";
    public List<Employee> Employees { get; set; } = [];
    public List<Tag> Tags { get; set; } = [];
    public List<WorkLog> WorkLogs { get; set; } = [];
}

public sealed class Tag
{
    public int Id { get; set; }
    public string Label { get; set; } = "";
    public List<Project> Projects { get; set; } = [];
}

public sealed class WorkLog
{
    public int Id { get; set; }
    public int EmployeeId { get; set; }
    public int ProjectId { get; set; }
    public decimal Hours { get; set; }
    public DateTime LoggedOn { get; set; }
    public string? Notes { get; set; }
    public Employee Employee { get; set; } = null!;
    public Project Project { get; set; } = null!;
}

public abstract class Notification
{
    public int Id { get; set; }
    public string Recipient { get; set; } = "";
}
public sealed class EmailNotification : Notification { public string Subject { get; set; } = ""; }
public sealed class SmsNotification : Notification { public string PhoneNumber { get; set; } = ""; }

public abstract class VehicleTpt
{
    public int Id { get; set; }
    public string Make { get; set; } = "";
}
public sealed class CarTpt : VehicleTpt { public int Doors { get; set; } }
public sealed class TruckTpt : VehicleTpt { public int PayloadKg { get; set; } }

public abstract class AssetTpc
{
    public int Id { get; set; }
    public string Serial { get; set; } = "";
}
public sealed class LaptopAsset : AssetTpc { public int RamGb { get; set; } }
public sealed class ServerAsset : AssetTpc { public int RackUnits { get; set; } }

[Collection("OrmCompat")]
public sealed class EfCoreLinqQuerySuite(OrmServerFixture fx, ITestOutputHelper log)
{
    private static readonly Guid BadgeAlice = Guid.Parse("11111111-1111-1111-1111-111111111111");
    private static readonly Guid BadgeBob = Guid.Parse("22222222-2222-2222-2222-222222222222");
    private static readonly Guid BadgeCarol = Guid.Parse("33333333-3333-3333-3333-333333333333");
    private static readonly Guid BadgeDave = Guid.Parse("44444444-4444-4444-4444-444444444444");
    private static readonly Guid BadgeEve = Guid.Parse("55555555-5555-5555-5555-555555555555");

    private static async Task SeedAsync(LinqDbContext ctx)
    {
        await ctx.Database.EnsureCreatedAsync();

        var eng = new Department { Name = "Engineering", Budget = 500_000m, IsArchived = false };
        var ops = new Department { Name = "Operations", Budget = 250_000m, IsArchived = false };
        var emptyDept = new Department { Name = "Research", Budget = 100_000m, IsArchived = false };
        var legacy = new Department { Name = "Legacy", Budget = 10_000m, IsArchived = true };

        var tCore = new Tag { Label = "core" };
        var tUrgent = new Tag { Label = "urgent" };
        var tInfra = new Tag { Label = "infra" };

        var pAlpha = new Project { Code = "PRJ-A", Title = "Alpha Engine", Tags = [tCore, tUrgent] };
        var pBeta = new Project { Code = "PRJ-B", Title = "Beta Cloud", Tags = [tInfra] };
        var pGamma = new Project { Code = "PRJ-C", Title = "Gamma Tools", Tags = [tCore, tInfra] };

        var e1 = new Employee
        {
            Department = eng, FullName = "Alice Smith", Salary = 150_000m,
            HiredAt = new DateTime(2023, 3, 15, 9, 0, 0), BadgeId = BadgeAlice,
            Projects = [pAlpha, pBeta]
        };
        var e2 = new Employee
        {
            Department = eng, FullName = "Bob Jones", Salary = 130_000m,
            HiredAt = new DateTime(2024, 6, 1, 9, 0, 0), BadgeId = BadgeBob,
            Projects = [pAlpha]
        };
        var e3 = new Employee
        {
            Department = ops, FullName = "Carol White", Salary = 110_000m,
            HiredAt = new DateTime(2022, 11, 20, 9, 0, 0), BadgeId = BadgeCarol,
            Projects = [pBeta, pGamma]
        };
        var e4 = new Employee
        {
            Department = ops, FullName = "Dave Brown", Salary = 95_000m,
            HiredAt = new DateTime(2025, 1, 10, 9, 0, 0), BadgeId = BadgeDave,
            Projects = [pGamma]
        };
        var e5 = new Employee
        {
            Department = null, FullName = "Eve Contractor", Salary = 80_000m,
            HiredAt = new DateTime(2025, 2, 1, 9, 0, 0), BadgeId = BadgeEve,
            Projects = []
        };

        var logs = new[]
        {
            new WorkLog { Employee = e1, Project = pAlpha, Hours = 8.5m, LoggedOn = new DateTime(2026, 1, 5), Notes = "Core query engine" },
            new WorkLog { Employee = e1, Project = pAlpha, Hours = 6.0m, LoggedOn = new DateTime(2026, 1, 6), Notes = "Index tuning" },
            new WorkLog { Employee = e1, Project = pBeta, Hours = 4.5m, LoggedOn = new DateTime(2026, 1, 7), Notes = null },
            new WorkLog { Employee = e2, Project = pAlpha, Hours = 7.0m, LoggedOn = new DateTime(2026, 1, 5), Notes = "Bug fix" },
            new WorkLog { Employee = e3, Project = pBeta, Hours = 9.0m, LoggedOn = new DateTime(2026, 1, 5), Notes = "Deploy" },
            new WorkLog { Employee = e3, Project = pGamma, Hours = 3.5m, LoggedOn = new DateTime(2026, 1, 8), Notes = "CLI tool" },
            new WorkLog { Employee = e4, Project = pGamma, Hours = 5.0m, LoggedOn = new DateTime(2026, 1, 9), Notes = "Docs" },
        };

        ctx.Departments.AddRange(eng, ops, emptyDept, legacy);
        ctx.Employees.AddRange(e1, e2, e3, e4, e5);
        ctx.WorkLogs.AddRange(logs);

        ctx.Notifications.AddRange(
            new EmailNotification { Recipient = "a@x.com", Subject = "Welcome" },
            new SmsNotification { Recipient = "+1555", PhoneNumber = "+15551234" });

        ctx.VehiclesTpt.AddRange(
            new CarTpt { Make = "Honda", Doors = 4 },
            new TruckTpt { Make = "Volvo", PayloadKg = 12000 });

        ctx.AssetsTpc.AddRange(
            new LaptopAsset { Serial = "L-100", RamGb = 32 },
            new ServerAsset { Serial = "S-200", RackUnits = 2 });

        await ctx.SaveChangesAsync();
    }

    [Fact]
    public async Task Linq_Include_ThenInclude_FilteredInclude_AsSplitQuery()
    {
        var result = await fx.RunDualAsync("EfLinqInc", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<LinqDbContext>().UseSqlServer(connStr).Options;
            await using (var seed = new LinqDbContext(opts)) await SeedAsync(seed);

            await using var ctx = new LinqDbContext(opts);

            // Single-query multi-level Include + ThenInclude + Filtered Include
            var singleQuery = await ctx.Departments
                .Include(d => d.Employees.OrderBy(e => e.FullName))
                    .ThenInclude(e => e.WorkLogs.Where(w => w.Hours >= 5.0m).OrderBy(w => w.LoggedOn))
                .Include(d => d.Employees)
                    .ThenInclude(e => e.Projects.OrderBy(p => p.Code))
                        .ThenInclude(p => p.Tags.OrderBy(t => t.Label))
                .OrderBy(d => d.Name)
                .AsNoTracking()
                .ToListAsync();

            // AsSplitQuery on exact same graph
            var splitQuery = await ctx.Departments
                .Include(d => d.Employees.OrderBy(e => e.FullName))
                    .ThenInclude(e => e.WorkLogs.Where(w => w.Hours >= 5.0m).OrderBy(w => w.LoggedOn))
                .Include(d => d.Employees)
                    .ThenInclude(e => e.Projects.OrderBy(p => p.Code))
                        .ThenInclude(p => p.Tags.OrderBy(t => t.Label))
                .OrderBy(d => d.Name)
                .AsSplitQuery()
                .AsNoTracking()
                .ToListAsync();

            static object Shape(List<Department> depts) => depts.Select(d => new
            {
                d.Name,
                Employees = d.Employees.Select(e => new
                {
                    e.FullName,
                    BigLogHours = e.WorkLogs.Select(w => w.Hours).ToList(),
                    ProjectTags = e.Projects.Select(p => $"{p.Code}:{string.Join(",", p.Tags.Select(t => t.Label))}").ToList(),
                }).ToList()
            }).ToList();

            var singleShape = Shape(singleQuery);
            var splitShape = Shape(splitQuery);
            Assert.Equal(
                System.Text.Json.JsonSerializer.Serialize(singleShape),
                System.Text.Json.JsonSerializer.Serialize(splitShape));

            return new { singleShape, splitShape };
        }, log);

        Assert.NotNull(result);
    }

    [Fact]
    public async Task Linq_GroupBy_Aggregates_Having_OrderBy_Skip_Take()
    {
        var result = await fx.RunDualAsync("EfLinqGrp", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<LinqDbContext>().UseSqlServer(connStr).Options;
            await using (var seed = new LinqDbContext(opts)) await SeedAsync(seed);

            await using var ctx = new LinqDbContext(opts);

            // GroupBy + aggregates + HAVING
            var byDept = await ctx.Employees
                .Where(e => e.Department != null)
                .GroupBy(e => e.Department!.Name)
                .Select(g => new
                {
                    Dept = g.Key,
                    Count = g.Count(),
                    TotalSalary = g.Sum(x => x.Salary),
                    AvgSalary = g.Average(x => x.Salary),
                    MinSalary = g.Min(x => x.Salary),
                    MaxSalary = g.Max(x => x.Salary),
                })
                .Where(x => x.Count >= 2 && x.TotalSalary > 200_000m)
                .OrderByDescending(x => x.TotalSalary)
                .ToListAsync();

            // Multi-column GroupBy
            var byEmpProj = await ctx.WorkLogs
                .GroupBy(w => new { w.Employee.FullName, w.Project.Code })
                .Select(g => new
                {
                    g.Key.FullName,
                    g.Key.Code,
                    Entries = g.Count(),
                    Hours = g.Sum(x => x.Hours),
                })
                .OrderByDescending(x => x.Hours)
                .ThenBy(x => x.FullName)
                .ThenBy(x => x.Code)
                .ToListAsync();

            // OFFSET/FETCH pagination variants: Skip(0).Take(2), Skip(1).Take(2), Skip(3) without Take
            var page1 = await ctx.Employees.OrderBy(e => e.Salary).ThenBy(e => e.FullName).Skip(0).Take(2).Select(e => e.FullName).ToListAsync();
            var page2 = await ctx.Employees.OrderBy(e => e.Salary).ThenBy(e => e.FullName).Skip(1).Take(2).Select(e => e.FullName).ToListAsync();
            var tailOnly = await ctx.Employees.OrderBy(e => e.Salary).ThenBy(e => e.FullName).Skip(3).Select(e => e.FullName).ToListAsync();

            return new { byDept, byEmpProj, page1, page2, tailOnly };
        }, log);

        Assert.Equal(2, result.byDept.Count);
        Assert.Equal(2, result.page1.Count);
        Assert.Equal(2, result.page2.Count);
        Assert.Equal(2, result.tailOnly.Count);
    }

    [Fact]
    public async Task Linq_Contains_OpenJson_And_ParameterizedIn_EmptySingleMany()
    {
        var result = await fx.RunDualAsync("EfLinqContains", async (connStr, _) =>
        {
            // 1. Default SQL Server compat (160) -> EF Core 8/9/10 translates Contains via OPENJSON WITH schema
            var optsOpenJson = new DbContextOptionsBuilder<LinqDbContext>()
                .UseSqlServer(connStr, s => s.UseCompatibilityLevel(160))
                .Options;
            await using (var seed = new LinqDbContext(optsOpenJson)) await SeedAsync(seed);

            // 2. Compat 120 (pre-2016) -> EF Core translates Contains via parameterized IN (@p0, @p1, ...)
            var optsParamIn = new DbContextOptionsBuilder<LinqDbContext>()
                .UseSqlServer(connStr, s => s.UseCompatibilityLevel(120))
                .Options;

            async Task<object> RunContainsMatrix(DbContextOptions<LinqDbContext> opts)
            {
                await using var ctx = new LinqDbContext(opts);
                var allIds = await ctx.Employees.OrderBy(e => e.FullName).Select(e => e.Id).ToListAsync();

                var emptyIds = new List<int>();
                var oneId = new List<int> { allIds[0] };
                var manyIds = new List<int> { allIds[0], allIds[2], allIds[4] };
                var names = new List<string> { "Alice Smith", "Dave Brown", "Nobody" };
                var badges = new List<Guid> { BadgeBob, BadgeEve };
                var salaries = new List<decimal> { 150_000m, 95_000m };

                var byEmpty = await ctx.Employees.Where(e => emptyIds.Contains(e.Id)).Select(e => e.FullName).ToListAsync();
                var byOne = await ctx.Employees.Where(e => oneId.Contains(e.Id)).Select(e => e.FullName).ToListAsync();
                var byMany = await ctx.Employees.Where(e => manyIds.Contains(e.Id)).OrderBy(e => e.FullName).Select(e => e.FullName).ToListAsync();
                var byNames = await ctx.Employees.Where(e => names.Contains(e.FullName)).OrderBy(e => e.FullName).Select(e => e.FullName).ToListAsync();
                var byBadges = await ctx.Employees.Where(e => badges.Contains(e.BadgeId)).OrderBy(e => e.FullName).Select(e => e.FullName).ToListAsync();
                var bySalaries = await ctx.Employees.Where(e => salaries.Contains(e.Salary)).OrderBy(e => e.FullName).Select(e => e.FullName).ToListAsync();
                var notIn = await ctx.Employees.Where(e => !manyIds.Contains(e.Id)).OrderBy(e => e.FullName).Select(e => e.FullName).ToListAsync();

                return new { byEmpty, byOne, byMany, byNames, byBadges, bySalaries, notIn };
            }

            var openJsonRes = await RunContainsMatrix(optsOpenJson);
            var paramInRes = await RunContainsMatrix(optsParamIn);
            Assert.Equal(
                System.Text.Json.JsonSerializer.Serialize(openJsonRes),
                System.Text.Json.JsonSerializer.Serialize(paramInRes));

            return new { openJsonRes, paramInRes };
        }, log);

        Assert.NotNull(result);
    }

    [Fact]
    public async Task Linq_LeftJoin_Projections_OuterApplyTopN_SetOps_AnyAll()
    {
        var result = await fx.RunDualAsync("EfLinqJoin", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<LinqDbContext>().UseSqlServer(connStr).Options;
            await using (var seed = new LinqDbContext(opts)) await SeedAsync(seed);

            await using var ctx = new LinqDbContext(opts);

            // Classic GroupJoin + DefaultIfEmpty (LEFT JOIN)
            var deptEmployeesLeft = await (
                from d in ctx.Departments
                join e in ctx.Employees on d.Id equals e.DepartmentId into empGroup
                from e in empGroup.DefaultIfEmpty()
                orderby d.Name, e == null ? "" : e.FullName
                select new
                {
                    Dept = d.Name,
                    Emp = e == null ? "(vacant)" : e.FullName,
                }).ToListAsync();

            // EF Core 10 native LeftJoin operator
            var empDeptLeftJoin = await ctx.Employees
                .LeftJoin(
                    ctx.Departments,
                    e => e.DepartmentId,
                    d => (int?)d.Id,
                    (e, d) => new
                    {
                        e.FullName,
                        DeptName = d != null ? d.Name : "Unassigned",
                    })
                .OrderBy(x => x.FullName)
                .ToListAsync();

            // Correlated Top-N projection (generates OUTER APPLY / ROW_NUMBER)
            var empTopLogs = await ctx.Employees
                .OrderBy(e => e.FullName)
                .Select(e => new
                {
                    e.FullName,
                    LogCount = e.WorkLogs.Count,
                    TopLogs = e.WorkLogs
                        .OrderByDescending(w => w.Hours)
                        .ThenBy(w => w.LoggedOn)
                        .Take(2)
                        .Select(w => new { w.Hours, Note = w.Notes ?? "(none)" })
                        .ToList(),
                })
                .ToListAsync();

            // Any / All
            var deptsWithHighEarners = await ctx.Departments
                .Where(d => d.Employees.Any(e => e.Salary >= 140_000m))
                .Select(d => d.Name)
                .OrderBy(n => n)
                .ToListAsync();
            var deptsAllAbove100k = await ctx.Departments
                .Where(d => d.Employees.Any() && d.Employees.All(e => e.Salary >= 100_000m))
                .Select(d => d.Name)
                .OrderBy(n => n)
                .ToListAsync();

            // Set operations: Union, Concat, Intersect, Except, Distinct
            var highSalNames = ctx.Employees.Where(e => e.Salary >= 110_000m).Select(e => e.FullName);
            var recentHireNames = ctx.Employees.Where(e => e.HiredAt >= new DateTime(2024, 1, 1)).Select(e => e.FullName);

            var union = await highSalNames.Union(recentHireNames).OrderBy(x => x).ToListAsync();
            var intersect = await highSalNames.Intersect(recentHireNames).OrderBy(x => x).ToListAsync();
            var except = await highSalNames.Except(recentHireNames).OrderBy(x => x).ToListAsync();
            var concatCount = await highSalNames.Concat(recentHireNames).CountAsync();
            var distinctCodes = await ctx.WorkLogs.Select(w => w.Project.Code).Distinct().OrderBy(x => x).ToListAsync();

            return new
            {
                deptEmployeesLeft,
                empDeptLeftJoin,
                empTopLogs,
                deptsWithHighEarners,
                deptsAllAbove100k,
                union,
                intersect,
                except,
                concatCount,
                distinctCodes,
            };
        }, log);

        Assert.Contains(result.deptEmployeesLeft, x => x.Dept == "Research" && x.Emp == "(vacant)");
        Assert.Contains(result.empDeptLeftJoin, x => x.FullName == "Eve Contractor" && x.DeptName == "Unassigned");
        Assert.Single(result.deptsWithHighEarners);
        Assert.Single(result.deptsAllAbove100k);
    }

    [Fact]
    public async Task Linq_StringDate_FromSqlInterpolated_SqlQuery_ExecuteUpdateDelete()
    {
        var result = await fx.RunDualAsync("EfLinqOps", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<LinqDbContext>().UseSqlServer(connStr).Options;
            await using (var seed = new LinqDbContext(opts)) await SeedAsync(seed);

            await using var ctx = new LinqDbContext(opts);

            // String & DateTime functions
            var strOps = await ctx.Employees
                .Where(e => e.FullName.StartsWith("A") || e.FullName.EndsWith("White") || EF.Functions.Like(e.FullName, "%Jones%"))
                .OrderBy(e => e.FullName)
                .Select(e => new
                {
                    Upper = e.FullName.ToUpper(),
                    Lower = e.FullName.ToLower(),
                    First5 = e.FullName.Substring(0, 5),
                    Len = e.FullName.Length,
                    HireYear = e.HiredAt.Year,
                    HireMonth = e.HiredAt.Month,
                    Plus10Days = e.HiredAt.AddDays(10).Day,
                    DaysTo2026 = EF.Functions.DateDiffDay(e.HiredAt, new DateTime(2026, 1, 1)),
                })
                .ToListAsync();

            // FromSqlInterpolated composed with LINQ Where + OrderBy + Skip/Take
            var minSalary = 100_000m;
            var fromSql = await ctx.Employees
                .FromSqlInterpolated($"SELECT * FROM [Employees] WHERE [Salary] >= {minSalary}")
                .Where(e => e.DepartmentId != null)
                .OrderByDescending(e => e.Salary)
                .Take(2)
                .Select(e => new { e.FullName, e.Salary })
                .ToListAsync();

            // Unmapped SqlQuery<T>
            var threshold = 6.0m;
            var sqlQueryRows = await ctx.Database
                .SqlQuery<WorkSummaryDto>($"""
                    SELECT p.[Code], COUNT(*) AS [LogCount], SUM(w.[Hours]) AS [TotalHours]
                    FROM [WorkLogs] w
                    INNER JOIN [Projects] p ON p.[Id] = w.[ProjectId]
                    WHERE w.[Hours] >= {threshold}
                    GROUP BY p.[Code]
                    ORDER BY p.[Code]
                    """)
                .ToListAsync();

            // ExecuteUpdate with subquery filter & multiple SetProperty
            var updatedRows = await ctx.WorkLogs
                .Where(w => w.Project.Code == "PRJ-A")
                .ExecuteUpdateAsync(s => s
                    .SetProperty(w => w.Hours, w => w.Hours + 1.0m)
                    .SetProperty(w => w.Notes, w => (w.Notes ?? "") + " [reviewed]"));

            var afterUpdate = await ctx.WorkLogs
                .Where(w => w.Project.Code == "PRJ-A")
                .OrderBy(w => w.Id)
                .Select(w => new { w.Hours, w.Notes })
                .ToListAsync();

            // ExecuteDelete with navigation filter
            var deletedRows = await ctx.WorkLogs
                .Where(w => w.Employee.FullName == "Dave Brown")
                .ExecuteDeleteAsync();

            var remainingLogs = await ctx.WorkLogs.CountAsync();

            return new
            {
                strOps,
                fromSql,
                sqlQueryRows,
                updatedRows,
                afterUpdate,
                deletedRows,
                remainingLogs,
            };
        }, log);

        Assert.Equal(3, result.strOps.Count);
        Assert.Equal(2, result.fromSql.Count);
        Assert.Equal(3, result.updatedRows);
        Assert.Equal(1, result.deletedRows);
        Assert.Equal(6, result.remainingLogs);
    }

    [Fact]
    public async Task Linq_Inheritance_Tph_Tpt_Tpc_And_GlobalQueryFilters()
    {
        var result = await fx.RunDualAsync("EfLinqInh", async (connStr, _) =>
        {
            var opts = new DbContextOptionsBuilder<LinqDbContext>().UseSqlServer(connStr).Options;
            await using (var seed = new LinqDbContext(opts)) await SeedAsync(seed);

            await using var ctx = new LinqDbContext(opts);

            // Global query filter vs IgnoreQueryFilters
            var activeDepts = await ctx.Departments.OrderBy(d => d.Name).Select(d => d.Name).ToListAsync();
            var allDepts = await ctx.Departments.IgnoreQueryFilters().OrderBy(d => d.Name).Select(d => d.Name).ToListAsync();

            // TPH
            var tphAll = await ctx.Notifications.OrderBy(n => n.Recipient).ToListAsync();
            var tphEmails = await ctx.Notifications.OfType<EmailNotification>().Select(e => e.Subject).ToListAsync();

            // TPT
            var tptAll = await ctx.VehiclesTpt.OrderBy(v => v.Make).ToListAsync();
            var tptTrucks = await ctx.VehiclesTpt.OfType<TruckTpt>().Select(t => new { t.Make, t.PayloadKg }).ToListAsync();

            // TPC (generates UNION ALL across LaptopAssets & ServerAssets!)
            var tpcAll = await ctx.AssetsTpc.OrderBy(a => a.Serial).ToListAsync();
            var tpcLaptops = await ctx.AssetsTpc.OfType<LaptopAsset>().Select(l => new { l.Serial, l.RamGb }).ToListAsync();

            return new
            {
                activeDepts,
                allDepts,
                tphTypes = tphAll.Select(x => $"{x.GetType().Name}:{x.Recipient}").ToList(),
                tphEmails,
                tptTypes = tptAll.Select(x => $"{x.GetType().Name}:{x.Make}").ToList(),
                tptTrucks,
                tpcTypes = tpcAll.Select(x => $"{x.GetType().Name}:{x.Serial}").ToList(),
                tpcLaptops,
            };
        }, log);

        Assert.Equal(3, result.activeDepts.Count);
        Assert.Equal(4, result.allDepts.Count);
        Assert.Equal(2, result.tphTypes.Count);
        Assert.Equal(2, result.tptTypes.Count);
        Assert.Equal(2, result.tpcTypes.Count);
    }

    public sealed class WorkSummaryDto
    {
        public string Code { get; set; } = "";
        public int LogCount { get; set; }
        public decimal TotalHours { get; set; }
    }
}
