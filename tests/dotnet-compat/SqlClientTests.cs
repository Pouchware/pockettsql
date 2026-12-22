using System.Data;
using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

[Collection("PocketTSQL")]
public sealed class SqlClientTests(PocketTSQLServerFixture fx)
{
    [Fact]
    public async Task OwnerPermissionProbeBindsAllArguments()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false));
        await conn.OpenAsync();
        await using var cmd = conn.CreateCommand();
        cmd.CommandText = """
            DECLARE @canRead INT = HAS_PERMS_BY_NAME(@objectName, 'OBJECT', 'SELECT');
            SELECT @canRead;
            """;
        cmd.Parameters.Add("@objectName", SqlDbType.NVarChar, 128).Value = "sys.all_columns";
        Assert.Equal(1, await cmd.ExecuteScalarAsync());
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task Handshake_And_All_Primitive_Types_Roundtrip(bool encrypt)
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: encrypt, pooling: false));
        await conn.OpenAsync();

        await using var cmd = conn.CreateCommand();
        cmd.CommandText = """
            SELECT
                @i AS IVal,
                @b AS BigVal,
                @d AS DecVal,
                @bit AS BitVal,
                @g AS GuidVal,
                @s AS StrVal,
                @dt AS DtVal,
                @bin AS BinVal,
                @nil AS NullVal
            """;
        var guid = Guid.Parse("A1B2C3D4-E5F6-4708-8910-111213141516");
        var dt = new DateTime(2026, 12, 12, 14, 30, 15, DateTimeKind.Unspecified);
        var bytes = new byte[] { 1, 2, 3, 4 };

        cmd.Parameters.Add(new SqlParameter("@i", SqlDbType.Int) { Value = 42 });
        cmd.Parameters.Add(new SqlParameter("@b", SqlDbType.BigInt) { Value = 9_000_000_000L });
        cmd.Parameters.Add(new SqlParameter("@d", SqlDbType.Decimal) { Precision = 18, Scale = 2, Value = 1234.56m });
        cmd.Parameters.Add(new SqlParameter("@bit", SqlDbType.Bit) { Value = true });
        cmd.Parameters.Add(new SqlParameter("@g", SqlDbType.UniqueIdentifier) { Value = guid });
        cmd.Parameters.Add(new SqlParameter("@s", SqlDbType.NVarChar, 100) { Value = "Merhaba Türkçe" });
        cmd.Parameters.Add(new SqlParameter("@dt", SqlDbType.DateTime2) { Value = dt });
        cmd.Parameters.Add(new SqlParameter("@bin", SqlDbType.VarBinary, 16) { Value = bytes });
        cmd.Parameters.Add(new SqlParameter("@nil", SqlDbType.NVarChar, 50) { Value = DBNull.Value });

        await using var rdr = await cmd.ExecuteReaderAsync();
        Assert.True(await rdr.ReadAsync());
        Assert.Equal(42, rdr.GetInt32(0));
        Assert.Equal(9_000_000_000L, rdr.GetInt64(1));
        Assert.Equal(1234.56m, rdr.GetDecimal(2));
        Assert.True(rdr.GetBoolean(3));
        Assert.Equal(guid, rdr.GetGuid(4));
        Assert.Equal("Merhaba Türkçe", rdr.GetString(5));
        Assert.Equal(dt, rdr.GetDateTime(6));
        Assert.Equal(bytes, (byte[])rdr.GetValue(7));
        Assert.True(await rdr.IsDBNullAsync(8));
    }

    [Fact]
    public async Task Pooling_ResetConnection_And_Transactions_And_StoredProc_Work()
    {
        var cs = fx.ConnectionString(encrypt: true, pooling: true);
        await using (var conn = new SqlConnection(cs))
        {
            await conn.OpenAsync();
            await using var setup = conn.CreateCommand();
            setup.CommandText = """
                IF OBJECT_ID(N'dbo.ScItems', N'U') IS NULL
                    CREATE TABLE dbo.ScItems (Id INT IDENTITY(1,1) PRIMARY KEY, Name NVARCHAR(100) NOT NULL);
                CREATE TABLE #PoolTmp (X INT);
                INSERT INTO #PoolTmp VALUES (1);
                """;
            await setup.ExecuteNonQueryAsync();
        }

        // Second pooled open triggers RESETCONNECTION: #PoolTmp must NOT exist
        await using (var conn2 = new SqlConnection(cs))
        {
            await conn2.OpenAsync();
            await using var check = conn2.CreateCommand();
            check.CommandText = "SELECT OBJECT_ID(N'tempdb..#PoolTmp')";
            var objId = await check.ExecuteScalarAsync();
            Assert.True(objId is null || objId == DBNull.Value);

            await using var tx = (SqlTransaction)await conn2.BeginTransactionAsync();
            await using (var ins = new SqlCommand("INSERT INTO dbo.ScItems (Name) VALUES (@n)", conn2, tx))
            {
                ins.Parameters.AddWithValue("@n", "RolledBack");
                await ins.ExecuteNonQueryAsync();
            }
            await tx.RollbackAsync();

            await using (var cnt = new SqlCommand("SELECT COUNT(*) FROM dbo.ScItems WHERE Name = N'RolledBack'", conn2))
            {
                Assert.Equal(0, Convert.ToInt32(await cnt.ExecuteScalarAsync()));
            }

            await using (var ddl = new SqlCommand("""
                CREATE OR ALTER PROCEDURE dbo.sp_ScEcho
                    @InVal INT,
                    @OutVal NVARCHAR(100) OUTPUT
                AS
                BEGIN
                    SET @OutVal = CONCAT(N'val=', @InVal);
                    RETURN 88;
                END
                """, conn2))
            {
                await ddl.ExecuteNonQueryAsync();
            }

            await using var sp = new SqlCommand("dbo.sp_ScEcho", conn2) { CommandType = CommandType.StoredProcedure };
            sp.Parameters.Add(new SqlParameter("@InVal", SqlDbType.Int) { Value = 123 });
            var outP = sp.Parameters.Add(new SqlParameter("@OutVal", SqlDbType.NVarChar, 100) { Direction = ParameterDirection.Output });
            var retP = sp.Parameters.Add(new SqlParameter("RETURN_VALUE", SqlDbType.Int) { Direction = ParameterDirection.ReturnValue });
            await sp.ExecuteNonQueryAsync();
            Assert.Equal("val=123", outP.Value);
            Assert.Equal(88, retP.Value);
        }
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task Large_Plp_NvarcharMax_And_VarbinaryMax_Roundtrip(bool encrypt)
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: encrypt, pooling: false));
        await conn.OpenAsync();

        var bigText = new string('X', 80_000) + "-ŞĞIİÖÜ";
        var bigBytes = Enumerable.Range(0, 90_000).Select(i => (byte)(i % 251)).ToArray();

        await using var cmd = new SqlCommand("SELECT @t AS BigText, @b AS BigBin", conn);
        cmd.Parameters.Add(new SqlParameter("@t", SqlDbType.NVarChar, -1) { Value = bigText });
        cmd.Parameters.Add(new SqlParameter("@b", SqlDbType.VarBinary, -1) { Value = bigBytes });

        await using var rdr = await cmd.ExecuteReaderAsync();
        Assert.True(await rdr.ReadAsync());
        Assert.Equal(bigText, rdr.GetString(0));
        Assert.Equal(bigBytes, (byte[])rdr.GetValue(1));
    }

    [Fact]
    public async Task SqlBulkCopy_Inserts_Mixed_Types_And_Nulls()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false));
        await conn.OpenAsync();

        await using (var ddl = new SqlCommand("""
            CREATE TABLE dbo.BulkItems (
                Id INT IDENTITY(1,1) PRIMARY KEY,
                Code NVARCHAR(50) NOT NULL,
                Note NVARCHAR(100) NULL,
                Amount DECIMAL(18,2) NOT NULL,
                Active BIT NOT NULL,
                Uid UNIQUEIDENTIFIER NOT NULL
            )
            """, conn))
        {
            await ddl.ExecuteNonQueryAsync();
        }

        var dt = new DataTable();
        dt.Columns.Add("Code", typeof(string));
        dt.Columns.Add("Note", typeof(string));
        dt.Columns.Add("Amount", typeof(decimal));
        dt.Columns.Add("Active", typeof(bool));
        dt.Columns.Add("Uid", typeof(Guid));

        var g0 = Guid.Parse("11111111-2222-3333-4444-555555555555");
        for (int i = 0; i < 250; i++)
        {
            dt.Rows.Add($"C-{i}", i % 2 == 0 ? $"Note {i}" : DBNull.Value, 10.25m + i, i % 2 == 0, g0);
        }

        using var bulk = new SqlBulkCopy(conn)
        {
            DestinationTableName = "dbo.BulkItems",
            BatchSize = 100
        };
        bulk.ColumnMappings.Add("Code", "Code");
        bulk.ColumnMappings.Add("Note", "Note");
        bulk.ColumnMappings.Add("Amount", "Amount");
        bulk.ColumnMappings.Add("Active", "Active");
        bulk.ColumnMappings.Add("Uid", "Uid");
        await bulk.WriteToServerAsync(dt);

        await using var cnt = new SqlCommand("SELECT COUNT(*), SUM(Amount) FROM dbo.BulkItems", conn);
        await using var rdr = await cnt.ExecuteReaderAsync();
        Assert.True(await rdr.ReadAsync());
        Assert.Equal(250, Convert.ToInt32(rdr.GetValue(0)));
        Assert.Equal(10.25m * 250 + (249m * 250m / 2m), rdr.GetDecimal(1));
    }

    [Fact]
    public async Task Attention_Cancellation_Interrupts_Heavy_Query_And_Keeps_Connection_Healthy()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: true, pooling: false));
        await conn.OpenAsync();

        await using var cmd = new SqlCommand("""
            DECLARE @i INT = 0;
            WHILE @i < 1000000
            BEGIN
                SET @i = @i + 1;
            END
            SELECT @i;
            """, conn);

        using var cts = new CancellationTokenSource(TimeSpan.FromMilliseconds(150));
        await Assert.ThrowsAnyAsync<Exception>(() => cmd.ExecuteScalarAsync(cts.Token));

        await using var health = new SqlCommand("SELECT 42", conn);
        Assert.Equal(42, Convert.ToInt32(await health.ExecuteScalarAsync()));
    }

    [Fact]
    public async Task Login_Password_Verification_Rejects_Invalid_Password_With_18456()
    {
        await using (var admin = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false)))
        {
            await admin.OpenAsync();
            await using var createLogin = new SqlCommand(
                "DROP LOGIN IF EXISTS app_user; CREATE LOGIN app_user WITH PASSWORD = N'StrongPass#9';",
                admin);
            await createLogin.ExecuteNonQueryAsync();
        }

        var badCs = $"Server=127.0.0.1,{fx.Port};Database=master;User Id=app_user;Password=WrongPass;Encrypt=False;TrustServerCertificate=True;Pooling=False;";
        var ex = await Assert.ThrowsAsync<SqlException>(async () =>
        {
            await using var badConn = new SqlConnection(badCs);
            await badConn.OpenAsync();
        });
        Assert.Equal(18456, ex.Number);

        var goodCs = $"Server=127.0.0.1,{fx.Port};Database=master;User Id=app_user;Password=StrongPass#9;Encrypt=False;TrustServerCertificate=True;Pooling=False;";
        await using var goodConn = new SqlConnection(goodCs);
        await goodConn.OpenAsync();
        await using var check = new SqlCommand("SELECT SUSER_SNAME()", goodConn);
        Assert.Equal("app_user", (string?)await check.ExecuteScalarAsync());
    }

    [Fact]
    public async Task Tvp_TableValuedParameter_Structured_Roundtrip()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false));
        await conn.OpenAsync();

        await using (var setup = new SqlCommand("""
            DROP PROCEDURE IF EXISTS dbo.usp_SumTvp;
            DROP TYPE IF EXISTS dbo.TvpItem;
            CREATE TYPE dbo.TvpItem AS TABLE (Id INT NOT NULL, Amt DECIMAL(10,2) NOT NULL);
            """, conn))
        {
            await setup.ExecuteNonQueryAsync();
        }

        await using (var procCmd = new SqlCommand("""
            CREATE PROCEDURE dbo.usp_SumTvp
                @Rows dbo.TvpItem READONLY
            AS
            BEGIN
                SELECT COUNT(*) AS Cnt, SUM(Amt) AS Total FROM @Rows;
            END
            """, conn))
        {
            await procCmd.ExecuteNonQueryAsync();
        }

        var tvp = new DataTable();
        tvp.Columns.Add("Id", typeof(int));
        tvp.Columns.Add("Amt", typeof(decimal));
        tvp.Rows.Add(1, 12.50m);
        tvp.Rows.Add(2, 7.75m);

        await using var call = new SqlCommand("dbo.usp_SumTvp", conn)
        {
            CommandType = CommandType.StoredProcedure
        };
        var p = call.Parameters.AddWithValue("@Rows", tvp);
        p.SqlDbType = SqlDbType.Structured;
        p.TypeName = "dbo.TvpItem";

        await using var rdr = await call.ExecuteReaderAsync();
        Assert.True(await rdr.ReadAsync());
        Assert.Equal(2, Convert.ToInt32(rdr.GetValue(0)));
        Assert.Equal(20.25m, rdr.GetDecimal(1));
    }

    [Fact]
    public async Task Tvp_In_Parameterized_Text_Command()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false));
        await conn.OpenAsync();
        await using (var setup = new SqlCommand("""
            DROP TYPE IF EXISTS dbo.TvpTextItem;
            CREATE TYPE dbo.TvpTextItem AS TABLE (Id INT NOT NULL, Name NVARCHAR(20) NULL);
            """, conn))
        {
            await setup.ExecuteNonQueryAsync();
        }

        var rows = new DataTable();
        rows.Columns.Add("Id", typeof(int));
        rows.Columns.Add("Name", typeof(string));
        rows.Rows.Add(1, "one");
        rows.Rows.Add(2, DBNull.Value);

        for (var run = 0; run < 2; run++)
        {
            await using var query = new SqlCommand("SELECT Id + @add, Name FROM @rows ORDER BY Id", conn);
            query.Parameters.AddWithValue("@add", 10);
            var p = query.Parameters.AddWithValue("@rows", rows);
            p.SqlDbType = SqlDbType.Structured;
            p.TypeName = "dbo.TvpTextItem";
            await using var rdr = await query.ExecuteReaderAsync();
            Assert.True(await rdr.ReadAsync());
            Assert.Equal(11, rdr.GetInt32(0));
            Assert.Equal("one", rdr.GetString(1));
            Assert.True(await rdr.ReadAsync());
            Assert.Equal(12, rdr.GetInt32(0));
            Assert.True(rdr.IsDBNull(1));
            Assert.False(await rdr.ReadAsync());
        }
    }

    [Fact]
    public async Task Mars_MultipleActiveResultSets_ConcurrentReaders_Work()
    {
        var cs = $"{fx.ConnectionString(encrypt: false, pooling: false)}MultipleActiveResultSets=True;";
        await using var conn = new SqlConnection(cs);
        await conn.OpenAsync();

        await using (var setup = new SqlCommand("""
            DROP TABLE IF EXISTS dbo.MarsChild;
            DROP TABLE IF EXISTS dbo.MarsParent;
            CREATE TABLE dbo.MarsParent (Id INT PRIMARY KEY, Name NVARCHAR(20));
            CREATE TABLE dbo.MarsChild (Id INT PRIMARY KEY, ParentId INT NOT NULL);
            INSERT INTO dbo.MarsParent VALUES (1, N'One'), (2, N'Two');
            INSERT INTO dbo.MarsChild VALUES (10, 1), (11, 1), (20, 2);
            """, conn))
        {
            await setup.ExecuteNonQueryAsync();
        }

        await using var parentCmd = new SqlCommand("SELECT Id, Name FROM dbo.MarsParent ORDER BY Id", conn);
        await using var parentRdr = await parentCmd.ExecuteReaderAsync();

        var results = new List<(int Id, string Name, int ChildCount)>();
        while (await parentRdr.ReadAsync())
        {
            int pid = parentRdr.GetInt32(0);
            string pname = parentRdr.GetString(1);

            await using var childCmd = new SqlCommand("SELECT COUNT(*) FROM dbo.MarsChild WHERE ParentId = @pid", conn);
            childCmd.Parameters.AddWithValue("@pid", pid);
            int cnt = Convert.ToInt32(await childCmd.ExecuteScalarAsync());
            results.Add((pid, pname, cnt));
        }

        Assert.Equal(2, results.Count);
        Assert.Equal((1, "One", 2), results[0]);
        Assert.Equal((2, "Two", 1), results[1]);
    }

    [Fact]
    public async Task Xml_And_SqlVariant_Roundtrip()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false));
        await conn.OpenAsync();

        await using var cmd = new SqlCommand("""
            DECLARE @x XML = N'<root k="v">hello</root>';
            DECLARE @v SQL_VARIANT = CAST(123 AS INT);
            SELECT
                @x AS XmlCol,
                @x.value('(/root/@k)[1]', 'NVARCHAR(10)') AS AttrVal,
                @v AS VarCol,
                CAST(SQL_VARIANT_PROPERTY(@v, 'BaseType') AS NVARCHAR(30)) AS VarBaseType;
            """, conn);

        await using var rdr = await cmd.ExecuteReaderAsync();
        Assert.True(await rdr.ReadAsync());
        Assert.Contains("hello", rdr.GetString(0));
        Assert.Equal("v", rdr.GetString(1));
        Assert.Equal(123, Convert.ToInt32(rdr.GetValue(2)));
        Assert.Equal("int", rdr.GetString(3));
    }

    [Fact]
    public async Task PrepareAsync_Temporal_Turkish_And_DdmRls()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false));
        await conn.OpenAsync();

        await using (var ddl = new SqlCommand("""
            CREATE TABLE dbo.SecEmployees (
                Id INT PRIMARY KEY,
                Tenant NVARCHAR(40) NOT NULL,
                Email NVARCHAR(100) MASKED WITH (FUNCTION = 'email()') NOT NULL,
                Salary INT MASKED WITH (FUNCTION = 'default()') NOT NULL,
                SysStart DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                SysEnd DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                PERIOD FOR SYSTEM_TIME (SysStart, SysEnd)
            ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.SecEmployeesHistory));

            INSERT INTO dbo.SecEmployees (Id, Tenant, Email, Salary) VALUES
                (1, N'alice', N'alice@example.com', 9000),
                (2, N'bob', N'bob@example.com', 8000);
            UPDATE dbo.SecEmployees SET Salary = 9500 WHERE Id = 1;

            CREATE USER alice WITHOUT LOGIN;
            GRANT SELECT ON dbo.SecEmployees TO alice;
            """, conn))
        {
            await ddl.ExecuteNonQueryAsync();
        }

        await using (var rls = new SqlCommand("""
            CREATE FUNCTION dbo.fn_tenant_sec(@t NVARCHAR(40))
            RETURNS TABLE
            WITH SCHEMABINDING
            AS RETURN SELECT 1 AS fn_result WHERE @t = USER_NAME() OR USER_NAME() = 'dbo';
            """, conn))
        {
            await rls.ExecuteNonQueryAsync();
        }

        await using (var pol = new SqlCommand("""
            CREATE SECURITY POLICY dbo.EmpFilter
            ADD FILTER PREDICATE dbo.fn_tenant_sec(Tenant) ON dbo.SecEmployees
            WITH (STATE = ON);
            """, conn))
        {
            await pol.ExecuteNonQueryAsync();
        }

        // Prepared command
        await using (var prep = new SqlCommand("SELECT Salary FROM dbo.SecEmployees WHERE Id = @id", conn))
        {
            var p = prep.Parameters.Add("@id", System.Data.SqlDbType.Int);
            p.Value = 1;
            await prep.PrepareAsync();
            var sal = Convert.ToInt32(await prep.ExecuteScalarAsync());
            Assert.Equal(9500, sal);
        }

        // Temporal history
        await using (var histCmd = new SqlCommand("SELECT COUNT(*) FROM dbo.SecEmployees FOR SYSTEM_TIME ALL WHERE Id = 1", conn))
        {
            var cnt = Convert.ToInt32(await histCmd.ExecuteScalarAsync());
            Assert.True(cnt >= 2);
        }

        // EXECUTE AS USER -> RLS + DDM
        await using (var aliceCmd = new SqlCommand("""
            EXECUTE AS USER = 'alice';
            SELECT Id, Email, Salary FROM dbo.SecEmployees;
            REVERT;
            """, conn))
        {
            await using var rdr = await aliceCmd.ExecuteReaderAsync();
            Assert.True(await rdr.ReadAsync());
            Assert.Equal(1, rdr.GetInt32(0));
            Assert.Equal("aXXX@XXXX.com", rdr.GetString(1));
            Assert.Equal(0, rdr.GetInt32(2));
            Assert.False(await rdr.ReadAsync());
        }
    }

    [Fact]
    public async Task Tds8_EncryptStrict_With_ServerCertificate_And_PlaintextRejected()
    {
        var tmpDir = Path.Combine(Path.GetTempPath(), $"pockettsql_tds8_{Guid.NewGuid():N}");
        Directory.CreateDirectory(tmpDir);
        var certPath = Path.Combine(tmpDir, "cert.pem");
        var keyPath = Path.Combine(tmpDir, "key.pem");

        using (var rsa = RSA.Create(2048))
        {
            var req = new CertificateRequest("CN=localhost", rsa, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
            var san = new SubjectAlternativeNameBuilder();
            san.AddDnsName("localhost");
            san.AddIpAddress(IPAddress.Loopback);
            req.CertificateExtensions.Add(san.Build());
            req.CertificateExtensions.Add(new X509BasicConstraintsExtension(false, false, 0, false));
            req.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.DigitalSignature | X509KeyUsageFlags.KeyEncipherment, false));
            req.CertificateExtensions.Add(new X509EnhancedKeyUsageExtension([new Oid("1.3.6.1.5.5.7.3.1")], false));

            using var cert = req.CreateSelfSigned(DateTimeOffset.UtcNow.AddMinutes(-5), DateTimeOffset.UtcNow.AddDays(7));
            await File.WriteAllTextAsync(certPath, cert.ExportCertificatePem());
            await File.WriteAllTextAsync(keyPath, rsa.ExportPkcs8PrivateKeyPem());
        }

        int port;
        using (var l = new TcpListener(IPAddress.Loopback, 0))
        {
            l.Start();
            port = ((IPEndPoint)l.LocalEndpoint).Port;
        }

        var repoRoot = PocketTSQLServerFixture.FindRepoRoot();
        var binPath = PocketTSQLServerFixture.ServerPath(repoRoot);

        var srvOut = new System.Text.StringBuilder();
        var srvErr = new System.Text.StringBuilder();
        using var proc = new Process
        {
            StartInfo = new ProcessStartInfo
            {
                FileName = binPath,
                Arguments = $"--host 127.0.0.1 --port {port} --sql-version 2025 --require-tds8 --tls-cert \"{certPath}\" --tls-key \"{keyPath}\" --sa-password StrongTds8Pass!2026 --memory",
                WorkingDirectory = repoRoot,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            }
        };
        proc.StartInfo.Environment["RUST_LOG"] = "pockettsql_tds=debug,pockettsql_server=info";
        proc.OutputDataReceived += (_, e) => { if (e.Data is not null) lock (srvOut) srvOut.AppendLine(e.Data); };
        proc.ErrorDataReceived += (_, e) => { if (e.Data is not null) lock (srvErr) srvErr.AppendLine(e.Data); };
        proc.Start();
        proc.BeginOutputReadLine();
        proc.BeginErrorReadLine();

        try
        {
            var strictCs = $"Server=127.0.0.1,{port};HostNameInCertificate=localhost;Database=master;User Id=sa;Password=StrongTds8Pass!2026;Encrypt=Strict;ServerCertificate={certPath};Pooling=False;Connect Timeout=10;";
            var deadline = DateTime.UtcNow.AddSeconds(15);
            Exception? lastErr = null;
            var connected = false;
            while (DateTime.UtcNow < deadline)
            {
                try
                {
                    await using var conn = new SqlConnection(strictCs);
                    await conn.OpenAsync();
                    await using var cmd = new SqlCommand("SELECT 42, CAST(SERVERPROPERTY('ProductMajorVersion') AS INT)", conn);
                    await using var rdr = await cmd.ExecuteReaderAsync();
                    Assert.True(await rdr.ReadAsync());
                    Assert.Equal(42, rdr.GetInt32(0));
                    Assert.Equal(17, rdr.GetInt32(1));
                    connected = true;
                    break;
                }
                catch (Exception ex)
                {
                    lastErr = ex;
                    await Task.Delay(100);
                }
            }
            string logs;
            lock (srvOut) lock (srvErr) { logs = $"EXITED={proc.HasExited}\nSTDOUT:\n{srvOut}\nSTDERR:\n{srvErr}"; }
            Assert.True(connected, $"Failed TDS 8.0 Encrypt=Strict connection: {lastErr}\n--- SERVER LOGS ---\n{logs}");

            // Plaintext TDS 7.4 connection must be rejected when --require-tds8 is active
            var plainCs = $"Server=127.0.0.1,{port};Database=master;User Id=sa;Password=StrongTds8Pass!2026;Encrypt=False;TrustServerCertificate=True;Pooling=False;Connect Timeout=3;";
            await Assert.ThrowsAnyAsync<Exception>(async () =>
            {
                await using var pconn = new SqlConnection(plainCs);
                await pconn.OpenAsync();
            });
        }
        finally
        {
            if (!proc.HasExited)
            {
                proc.Kill(entireProcessTree: true);
                await proc.WaitForExitAsync();
            }
            try { Directory.Delete(tmpDir, true); } catch { }
        }
    }

    [Fact]
    public async Task NTextTextImageAndLargeParamCountRpcWorks()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false));
        await conn.OpenAsync();

        await using (var ddl = new SqlCommand(
            "CREATE TABLE dbo.LegacyLobRpcTest (Id INT PRIMARY KEY, Nt NTEXT NULL, Tx TEXT NULL, Img IMAGE NULL, Val NVARCHAR(100) NULL);", conn))
        {
            await ddl.ExecuteNonQueryAsync();
        }

        // Explicit NText / Text / Image parameters
        await using (var ins = new SqlCommand(
            "INSERT INTO dbo.LegacyLobRpcTest (Id, Nt, Tx, Img, Val) VALUES (@id, @nt, @tx, @img, @v);", conn))
        {
            ins.Parameters.Add(new SqlParameter("@id", SqlDbType.Int) { Value = 1 });
            ins.Parameters.Add(new SqlParameter("@nt", SqlDbType.NText) { Value = "NText Unicode Türkçe" });
            ins.Parameters.Add(new SqlParameter("@tx", SqlDbType.Text) { Value = "Plain Text" });
            ins.Parameters.Add(new SqlParameter("@img", SqlDbType.Image) { Value = new byte[] { 0xDE, 0xAD, 0xBE, 0xEF } });
            ins.Parameters.Add(new SqlParameter("@v", SqlDbType.NVarChar, 100) { Value = "ok" });
            Assert.Equal(1, await ins.ExecuteNonQueryAsync());
        }

        // >400 parameters in one sp_executesql batch forces @params (>4000 chars) to be sent as 0x63 (NTEXT)
        var valuesClauses = new List<string>();
        await using (var big = new SqlCommand("", conn))
        {
            for (int r = 0; r < 85; r++)
            {
                var pId = $"@id{r}";
                var pNt = $"@nt{r}";
                var pTx = $"@tx{r}";
                var pImg = $"@img{r}";
                var pV = $"@v{r}";
                valuesClauses.Add($"({pId}, {pNt}, {pTx}, {pImg}, {pV})");
                big.Parameters.Add(new SqlParameter(pId, SqlDbType.Int) { Value = 100 + r });
                big.Parameters.Add(new SqlParameter(pNt, SqlDbType.NVarChar, 100) { Value = $"nt_{r}" });
                big.Parameters.Add(new SqlParameter(pTx, SqlDbType.NVarChar, 100) { Value = DBNull.Value });
                big.Parameters.Add(new SqlParameter(pImg, SqlDbType.VarBinary, 16) { Value = DBNull.Value });
                big.Parameters.Add(new SqlParameter(pV, SqlDbType.NVarChar, 100) { Value = $"val_{r}" });
            }
            big.CommandText = "INSERT INTO dbo.LegacyLobRpcTest (Id, Nt, Tx, Img, Val) VALUES " + string.Join(", ", valuesClauses) + ";";
            Assert.Equal(85, await big.ExecuteNonQueryAsync());
        }

        await using (var sel = new SqlCommand("SELECT COUNT(*), MAX(CAST(Nt AS NVARCHAR(MAX))) FROM dbo.LegacyLobRpcTest WHERE Id IN (1, 184);", conn))
        await using (var rdr = await sel.ExecuteReaderAsync())
        {
            Assert.True(await rdr.ReadAsync());
            Assert.Equal(2, rdr.GetInt32(0));
        }

        await using var drop = new SqlCommand("DROP TABLE dbo.LegacyLobRpcTest;", conn);
        await drop.ExecuteNonQueryAsync();
    }

    [Fact]
    public async Task LargeNvarcharMaxPlpStreamingAndGuidInListWork()
    {
        var g1 = Guid.Parse("9173da03-15fe-4a9e-8a53-bc5d291a35c0");
        var g2 = Guid.Parse("32024415-3d62-4357-b965-b5441c47f067");
        var bigText = new string('x', 520_000);

        await using (var setup = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false)))
        {
            await setup.OpenAsync();
            await using var ddl = new SqlCommand(
                "CREATE TABLE dbo.LargePlpItems (Id UNIQUEIDENTIFIER PRIMARY KEY, Pad NVARCHAR(4000) NOT NULL, Payload NVARCHAR(MAX) NOT NULL);",
                setup);
            await ddl.ExecuteNonQueryAsync();

            await using var ins = new SqlCommand(
                "INSERT INTO dbo.LargePlpItems (Id, Pad, Payload) VALUES (@id, @pad, @pl);",
                setup);
            ins.Parameters.Add(new SqlParameter("@id", SqlDbType.UniqueIdentifier) { Value = g1 });
            ins.Parameters.Add(new SqlParameter("@pad", SqlDbType.NVarChar, 4000) { Value = new string('p', 2020) });
            ins.Parameters.Add(new SqlParameter("@pl", SqlDbType.NVarChar, -1) { Value = bigText });
            Assert.Equal(1, await ins.ExecuteNonQueryAsync());
        }

        // Repeat across both unencrypted & TLS connections to catch any _inBytesPacket overshoot
        for (int iter = 0; iter < 12; iter++)
        {
            var encrypt = iter % 2 == 1;
            await using var conn = new SqlConnection(fx.ConnectionString(encrypt: encrypt, pooling: false));
            await conn.OpenAsync();
            await using var cmd = new SqlCommand(
                "SELECT Id, Pad, Payload FROM dbo.LargePlpItems WHERE Id = @id;",
                conn);
            cmd.Parameters.Add(new SqlParameter("@id", SqlDbType.UniqueIdentifier) { Value = g1 });
            await using var rdr = await cmd.ExecuteReaderAsync();
            Assert.True(await rdr.ReadAsync());
            Assert.Equal(g1, rdr.GetGuid(0));
            Assert.Equal(bigText, rdr.GetString(2));
        }

        // Test every byte alignment around a 4088-byte TDS packet boundary (incl. avail_in_pkt == 1)
        await using (var conn = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false)))
        {
            await conn.OpenAsync();
            for (int padChars = 2005; padChars <= 2015; padChars++)
            {
                await using var cmd = new SqlCommand(
                    $"SELECT REPLICATE(N'z', {padChars}) AS P, SUBSTRING(Payload, 1, 20000) AS S FROM dbo.LargePlpItems WHERE Id IN ('{g1}', '{g2}');",
                    conn);
                await using var rdr = await cmd.ExecuteReaderAsync();
                Assert.True(await rdr.ReadAsync());
                Assert.Equal(padChars, rdr.GetString(0).Length);
                Assert.Equal(20000, rdr.GetString(1).Length);
            }

            await using var drop = new SqlCommand("DROP TABLE dbo.LargePlpItems;", conn);
            await drop.ExecuteNonQueryAsync();
        }
    }

    [Fact]
    public async Task BatchWithDmlFollowedByPrintDoesNotHang()
    {
        await using var conn = new SqlConnection(fx.ConnectionString(encrypt: false, pooling: false));
        await conn.OpenAsync();
        var infos = new List<string>();
        conn.InfoMessage += (_, e) => infos.Add(e.Message);

        await using var cmd = new SqlCommand(
            @"
            CREATE TABLE dbo.PrintDoneCheck (Id INT PRIMARY KEY, Val NVARCHAR(20) NOT NULL);
            INSERT INTO dbo.PrintDoneCheck (Id, Val) VALUES (1, N'a');
            PRINT 'done 1';
            UPDATE dbo.PrintDoneCheck SET Val = N'b' WHERE Id = 1;
            PRINT 'done 2';
            DROP TABLE dbo.PrintDoneCheck;
            ",
            conn);
        cmd.CommandTimeout = 5;
        await cmd.ExecuteNonQueryAsync();

        Assert.Contains(infos, m => m.Contains("done 1"));
        Assert.Contains(infos, m => m.Contains("done 2"));
    }
}
