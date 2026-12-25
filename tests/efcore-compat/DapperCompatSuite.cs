using System.Data;
using Dapper;
using Microsoft.Data.SqlClient;
using Xunit;
using Xunit.Abstractions;

namespace EfCoreCompat;

[Collection("OrmCompat")]
public sealed class DapperCompatSuite(OrmServerFixture fx, ITestOutputHelper log)
{
    public sealed record OrgRow(int Id, string Name);
    public sealed record TeamRow(int Id, int OrgId, string Name);
    public sealed record MemberRow(int Id, int TeamId, string FullName, decimal Rate);
    public sealed record TaskRow(int Id, int MemberId, string Title, bool Done);

    private static async Task CreateSchemaAsync(SqlConnection conn)
    {
        await conn.ExecuteAsync("""
            CREATE TABLE dbo.Orgs (Id INT IDENTITY(1,1) PRIMARY KEY, Name NVARCHAR(80) NOT NULL);
            CREATE TABLE dbo.Teams (Id INT IDENTITY(1,1) PRIMARY KEY, OrgId INT NOT NULL REFERENCES dbo.Orgs(Id), Name NVARCHAR(80) NOT NULL);
            CREATE TABLE dbo.Members (
                Id INT IDENTITY(1,1) PRIMARY KEY,
                TeamId INT NOT NULL REFERENCES dbo.Teams(Id),
                FullName NVARCHAR(100) NOT NULL,
                Rate DECIMAL(18,2) NOT NULL,
                Badge UNIQUEIDENTIFIER NOT NULL DEFAULT NEWID()
            );
            CREATE TABLE dbo.Tasks (
                Id INT IDENTITY(1,1) PRIMARY KEY,
                MemberId INT NOT NULL REFERENCES dbo.Members(Id),
                Title NVARCHAR(120) NOT NULL,
                Done BIT NOT NULL DEFAULT 0
            );
            """);
    }

    [Fact]
    public async Task Dapper_Crud_DbString_ExecuteScalar_And_InListExpansion()
    {
        var result = await fx.RunDualAsync("DapCrud", async (connStr, _) =>
        {
            await using var conn = new SqlConnection(connStr);
            await conn.OpenAsync();
            await CreateSchemaAsync(conn);

            var orgId = await conn.ExecuteScalarAsync<int>(
                "INSERT INTO dbo.Orgs (Name) OUTPUT INSERTED.Id VALUES (@Name)",
                new { Name = new DbString { Value = "Acme", Length = 80, IsAnsi = false } });

            var teamId = await conn.ExecuteScalarAsync<int>(
                "INSERT INTO dbo.Teams (OrgId, Name) VALUES (@OrgId, @Name); SELECT CAST(SCOPE_IDENTITY() AS INT);",
                new { OrgId = orgId, Name = "Core" });

            var badge1 = Guid.Parse("aaaaaaaa-0000-0000-0000-000000000001");
            var badge2 = Guid.Parse("aaaaaaaa-0000-0000-0000-000000000002");
            var badge3 = Guid.Parse("aaaaaaaa-0000-0000-0000-000000000003");

            // Bulk multi-row ExecuteAsync with IEnumerable<T>
            var inserted = await conn.ExecuteAsync(
                "INSERT INTO dbo.Members (TeamId, FullName, Rate, Badge) VALUES (@TeamId, @FullName, @Rate, @Badge)",
                new[]
                {
                    new { TeamId = teamId, FullName = "Ada", Rate = 120.50m, Badge = badge1 },
                    new { TeamId = teamId, FullName = "Grace", Rate = 145.00m, Badge = badge2 },
                    new { TeamId = teamId, FullName = "Linus", Rate = 160.25m, Badge = badge3 },
                });

            // Scalar types including NULL
            var totalRate = await conn.ExecuteScalarAsync<decimal>("SELECT SUM(Rate) FROM dbo.Members");
            var missingName = await conn.ExecuteScalarAsync<string?>("SELECT FullName FROM dbo.Members WHERE Id = -999");

            // IN @ids expansion: empty, single, many, strings, Guids
            var emptyList = Array.Empty<int>();
            var byEmpty = (await conn.QueryAsync<string>("SELECT FullName FROM dbo.Members WHERE Id IN @Ids", new { Ids = emptyList })).ToList();
            var byOne = (await conn.QueryAsync<string>("SELECT FullName FROM dbo.Members WHERE Id IN @Ids", new { Ids = new[] { 2 } })).ToList();
            var byMany = (await conn.QueryAsync<string>("SELECT FullName FROM dbo.Members WHERE Id IN @Ids ORDER BY Id", new { Ids = new[] { 1, 3 } })).ToList();
            var byNames = (await conn.QueryAsync<decimal>("SELECT Rate FROM dbo.Members WHERE FullName IN @Names ORDER BY Rate", new { Names = new[] { "Ada", "Linus" } })).ToList();
            var byGuids = (await conn.QueryAsync<string>("SELECT FullName FROM dbo.Members WHERE Badge IN @Badges ORDER BY FullName", new { Badges = new[] { badge2, badge3 } })).ToList();

            // UPDATE & DELETE
            var upd = await conn.ExecuteAsync("UPDATE dbo.Members SET Rate = Rate + @Delta WHERE FullName = @Name", new { Delta = 10.00m, Name = "Ada" });
            var del = await conn.ExecuteAsync("DELETE FROM dbo.Members WHERE FullName = @Name", new { Name = "Linus" });
            var finalRows = (await conn.QueryAsync<(string FullName, decimal Rate)>("SELECT FullName, Rate FROM dbo.Members ORDER BY Id")).ToList();

            return new
            {
                orgId,
                teamId,
                inserted,
                totalRate,
                missingName,
                byEmpty,
                byOne,
                byMany,
                byNames,
                byGuids,
                upd,
                del,
                finalRows,
            };
        }, log);

        Assert.Equal(3, result.inserted);
        Assert.Equal(425.75m, result.totalRate);
        Assert.Null(result.missingName);
        Assert.Empty(result.byEmpty);
        Assert.Equal(["Grace"], result.byOne);
        Assert.Equal(["Ada", "Linus"], result.byMany);
        Assert.Equal([120.50m, 160.25m], result.byNames);
        Assert.Equal(["Grace", "Linus"], result.byGuids);
        Assert.Equal(2, result.finalRows.Count);
    }

    [Fact]
    public async Task Dapper_QueryMultiple_And_MultiMapping_4Way_InnerAndLeftJoin()
    {
        var result = await fx.RunDualAsync("DapMulti", async (connStr, _) =>
        {
            await using var conn = new SqlConnection(connStr);
            await conn.OpenAsync();
            await CreateSchemaAsync(conn);

            await conn.ExecuteAsync("""
                INSERT INTO dbo.Orgs (Name) VALUES (N'Acme'), (N'Globex');
                INSERT INTO dbo.Teams (OrgId, Name) VALUES (1, N'Platform'), (2, N'Infra');
                INSERT INTO dbo.Members (TeamId, FullName, Rate) VALUES (1, N'Ada', 100.00), (1, N'Grace', 110.00), (2, N'Alan', 120.00);
                INSERT INTO dbo.Tasks (MemberId, Title, Done) VALUES (1, N'Parser', 1), (1, N'Planner', 0), (3, N'Crypto', 1);
                """);

            // QueryMultiple with 4 result sets (including an empty one)
            using var multi = await conn.QueryMultipleAsync("""
                SELECT COUNT(*) FROM dbo.Orgs;
                SELECT Id, Name FROM dbo.Orgs ORDER BY Id;
                SELECT Id, Title FROM dbo.Tasks WHERE Done = 1 AND Title = N'NonExistent';
                SELECT m.FullName, COUNT(t.Id) AS TaskCount
                FROM dbo.Members m
                LEFT JOIN dbo.Tasks t ON t.MemberId = m.Id
                GROUP BY m.FullName
                ORDER BY m.FullName;
                """);
            var orgCount = await multi.ReadSingleAsync<int>();
            var orgs = (await multi.ReadAsync<OrgRow>()).ToList();
            var emptyTasks = (await multi.ReadAsync<(int Id, string Title)>()).ToList();
            var memberTaskCounts = (await multi.ReadAsync<(string FullName, int TaskCount)>()).ToList();

            // 4-way multi-mapping with LEFT JOIN (Grace has no tasks -> TaskRow is null!)
            var joined = (await conn.QueryAsync<OrgRow, TeamRow, MemberRow, TaskRow?, string>(
                """
                SELECT
                    o.Id, o.Name,
                    tm.Id, tm.OrgId, tm.Name,
                    m.Id, m.TeamId, m.FullName, m.Rate,
                    tk.Id, tk.MemberId, tk.Title, tk.Done
                FROM dbo.Orgs o
                INNER JOIN dbo.Teams tm ON tm.OrgId = o.Id
                INNER JOIN dbo.Members m ON m.TeamId = tm.Id
                LEFT JOIN dbo.Tasks tk ON tk.MemberId = m.Id
                ORDER BY o.Id, m.Id, ISNULL(tk.Id, 0)
                """,
                (o, tm, m, tk) => $"{o.Name}/{tm.Name}/{m.FullName}/{(tk == null ? "(none)" : $"{tk.Title}:{tk.Done}")}",
                splitOn: "Id,Id,Id")).ToList();

            return new { orgCount, orgs, emptyTasks, memberTaskCounts, joined };
        }, log);

        Assert.Equal(2, result.orgCount);
        Assert.Empty(result.emptyTasks);
        Assert.Equal(4, result.joined.Count);
        Assert.Contains("Acme/Platform/Grace/(none)", result.joined);
    }

    [Fact]
    public async Task Dapper_DynamicParameters_Output_InputOutput_ReturnValue_StoredProc()
    {
        var result = await fx.RunDualAsync("DapProc", async (connStr, _) =>
        {
            await using var conn = new SqlConnection(connStr);
            await conn.OpenAsync();

            await conn.ExecuteAsync("""
                CREATE PROCEDURE dbo.usp_ComputeBonus
                    @BaseSalary DECIMAL(18,2),
                    @Multiplier INT,
                    @RunningTotal DECIMAL(18,2) OUTPUT,
                    @BonusOut DECIMAL(18,2) OUTPUT,
                    @NoteOut NVARCHAR(100) OUTPUT
                AS
                BEGIN
                    SET NOCOUNT ON;
                    SET @BonusOut = @BaseSalary * @Multiplier / 10;
                    SET @RunningTotal = @RunningTotal + @BonusOut;
                    SET @NoteOut = N'Bonus=' + CAST(@BonusOut AS NVARCHAR(30));
                    SELECT @BonusOut AS Bonus, @RunningTotal AS Total, @NoteOut AS Note;
                    RETURN 42;
                END
                """);

            var p = new DynamicParameters();
            p.Add("@BaseSalary", 1000.00m, DbType.Decimal, precision: 18, scale: 2);
            p.Add("@Multiplier", 3, DbType.Int32);
            p.Add("@RunningTotal", 500.00m, DbType.Decimal, ParameterDirection.InputOutput, precision: 18, scale: 2);
            p.Add("@BonusOut", dbType: DbType.Decimal, direction: ParameterDirection.Output, precision: 18, scale: 2);
            p.Add("@NoteOut", dbType: DbType.String, size: 100, direction: ParameterDirection.Output);
            p.Add("@RetVal", dbType: DbType.Int32, direction: ParameterDirection.ReturnValue);

            var row = await conn.QuerySingleAsync<(decimal Bonus, decimal Total, string Note)>(
                "dbo.usp_ComputeBonus",
                p,
                commandType: CommandType.StoredProcedure);

            return new
            {
                rowBonus = row.Bonus,
                rowTotal = row.Total,
                rowNote = row.Note,
                outBonus = p.Get<decimal>("@BonusOut"),
                inOutTotal = p.Get<decimal>("@RunningTotal"),
                outNote = p.Get<string>("@NoteOut"),
                retVal = p.Get<int>("@RetVal"),
            };
        }, log);

        Assert.Equal(300.00m, result.rowBonus);
        Assert.Equal(800.00m, result.rowTotal);
        Assert.Equal(300.00m, result.outBonus);
        Assert.Equal(800.00m, result.inOutTotal);
        Assert.Equal("Bonus=300.00", result.outNote);
        Assert.Equal(42, result.retVal);
    }

    [Fact]
    public async Task Dapper_TableValuedParameter_StoredProc_And_AdHoc()
    {
        var result = await fx.RunDualAsync("DapTvp", async (connStr, _) =>
        {
            await using var conn = new SqlConnection(connStr);
            await conn.OpenAsync();

            await conn.ExecuteAsync("""
                CREATE TYPE dbo.OrderItemTvp AS TABLE (
                    Sku NVARCHAR(30) NOT NULL,
                    Qty INT NOT NULL,
                    UnitPrice DECIMAL(18,2) NOT NULL
                );
                CREATE TABLE dbo.ImportedItems (
                    Id INT IDENTITY(1,1) PRIMARY KEY,
                    Sku NVARCHAR(30) NOT NULL,
                    Qty INT NOT NULL,
                    UnitPrice DECIMAL(18,2) NOT NULL,
                    LineTotal AS (Qty * UnitPrice)
                );
                """);

            await conn.ExecuteAsync("""
                CREATE PROCEDURE dbo.usp_ImportItems @Items dbo.OrderItemTvp READONLY
                AS
                BEGIN
                    SET NOCOUNT ON;
                    INSERT INTO dbo.ImportedItems (Sku, Qty, UnitPrice)
                    SELECT Sku, Qty, UnitPrice FROM @Items;

                    SELECT Sku, Qty, UnitPrice, LineTotal
                    FROM dbo.ImportedItems
                    ORDER BY Sku;
                END
                """);

            var tvpTable = new DataTable();
            tvpTable.Columns.Add("Sku", typeof(string));
            tvpTable.Columns.Add("Qty", typeof(int));
            tvpTable.Columns.Add("UnitPrice", typeof(decimal));
            tvpTable.Rows.Add("SKU-A", 2, 15.50m);
            tvpTable.Rows.Add("SKU-B", 5, 4.00m);
            tvpTable.Rows.Add("SKU-C", 1, 99.95m);

            // 1. TVP via Stored Procedure
            var procRows = (await conn.QueryAsync<(string Sku, int Qty, decimal UnitPrice, decimal LineTotal)>(
                "dbo.usp_ImportItems",
                new { Items = tvpTable.AsTableValuedParameter("dbo.OrderItemTvp") },
                commandType: CommandType.StoredProcedure)).ToList();

            // 2. TVP via Ad-Hoc parameterized SQL
            var adHocTotal = await conn.ExecuteScalarAsync<decimal>(
                "SELECT SUM(Qty * UnitPrice) FROM @Batch",
                new { Batch = tvpTable.AsTableValuedParameter("dbo.OrderItemTvp") });

            // 3. Empty TVP
            var emptyTvp = tvpTable.Clone();
            var emptyCount = await conn.ExecuteScalarAsync<int>(
                "SELECT COUNT(*) FROM @Batch",
                new { Batch = emptyTvp.AsTableValuedParameter("dbo.OrderItemTvp") });

            return new { procRows, adHocTotal, emptyCount };
        }, log);

        Assert.Equal(3, result.procRows.Count);
        Assert.Equal(150.95m, result.adHocTotal);
        Assert.Equal(0, result.emptyCount);
    }

    [Fact]
    public async Task Dapper_AsyncStreaming_Unbuffered_And_TransactionRollback()
    {
        var result = await fx.RunDualAsync("DapStream", async (connStr, _) =>
        {
            await using var conn = new SqlConnection(connStr);
            await conn.OpenAsync();
            await conn.ExecuteAsync("CREATE TABLE dbo.StreamNums (N INT PRIMARY KEY, Label NVARCHAR(40) NOT NULL);");

            // Transaction commit
            await using (var tx1 = await conn.BeginTransactionAsync())
            {
                var rows = Enumerable.Range(1, 200).Select(i => new { N = i, Label = $"row-{i:D3}" });
                await conn.ExecuteAsync("INSERT INTO dbo.StreamNums (N, Label) VALUES (@N, @Label)", rows, tx1);
                await tx1.CommitAsync();
            }

            // Transaction rollback
            await using (var tx2 = await conn.BeginTransactionAsync())
            {
                await conn.ExecuteAsync("DELETE FROM dbo.StreamNums WHERE N <= 50", transaction: tx2);
                await conn.ExecuteAsync("INSERT INTO dbo.StreamNums (N, Label) VALUES (999, N'ghost')", transaction: tx2);
                await tx2.RollbackAsync();
            }

            // Async unbuffered streaming via ExecuteReaderAsync + GetRowParser
            int streamedCount = 0;
            int sum = 0;
            string? firstLabel = null;
            string? lastLabel = null;
            await using (var reader = await conn.ExecuteReaderAsync("SELECT N, Label FROM dbo.StreamNums ORDER BY N"))
            {
                var parser = reader.GetRowParser<(int N, string Label)>();
                while (await reader.ReadAsync())
                {
                    var row = parser(reader);
                    streamedCount++;
                    sum += row.N;
                    firstLabel ??= row.Label;
                    lastLabel = row.Label;
                }
            }

            return new { streamedCount, sum, firstLabel, lastLabel };
        }, log);

        Assert.Equal(200, result.streamedCount);
        Assert.Equal(20100, result.sum);
        Assert.Equal("row-001", result.firstLabel);
        Assert.Equal("row-200", result.lastLabel);
    }
}
