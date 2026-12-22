using System.Data;
using System.Security.Cryptography;
using System.Text;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

internal sealed class TestRsaKeyStoreProvider : SqlColumnEncryptionKeyStoreProvider
{
    public const string ProviderName = "TEST_RSA_PROVIDER";
    private readonly RSA _rsa;

    public TestRsaKeyStoreProvider(RSA rsa) => _rsa = rsa;

    public override byte[] DecryptColumnEncryptionKey(
        string masterKeyPath,
        string encryptionAlgorithm,
        byte[] encryptedColumnEncryptionKey)
    {
        if (encryptedColumnEncryptionKey.Length < 2 || encryptedColumnEncryptionKey[0] != 0x01)
        {
            throw new CryptographicException("Invalid CEK envelope format.");
        }
        return _rsa.Decrypt(encryptedColumnEncryptionKey[1..], RSAEncryptionPadding.OaepSHA1);
    }

    public override byte[] EncryptColumnEncryptionKey(
        string masterKeyPath,
        string encryptionAlgorithm,
        byte[] columnEncryptionKey)
    {
        var cipher = _rsa.Encrypt(columnEncryptionKey, RSAEncryptionPadding.OaepSHA1);
        var envelope = new byte[1 + cipher.Length];
        envelope[0] = 0x01;
        Buffer.BlockCopy(cipher, 0, envelope, 1, cipher.Length);
        return envelope;
    }
}

public class AlwaysEncryptedTests : IClassFixture<PocketTSQLServerFixture>
{
    private static readonly RSA SharedRsa = RSA.Create(2048);
    private static readonly object InitLock = new();
    private static bool _registered;

    private readonly PocketTSQLServerFixture _fx;

    public AlwaysEncryptedTests(PocketTSQLServerFixture fx)
    {
        _fx = fx;
        lock (InitLock)
        {
            if (!_registered)
            {
                SqlConnection.RegisterColumnEncryptionKeyStoreProviders(
                    new Dictionary<string, SqlColumnEncryptionKeyStoreProvider>
                    {
                        { TestRsaKeyStoreProvider.ProviderName, new TestRsaKeyStoreProvider(SharedRsa) }
                    });
                _registered = true;
            }
        }
    }

    [Fact]
    public async Task DeterministicAndRandomizedEndToEndRoundTrip()
    {
        var provider = new TestRsaKeyStoreProvider(SharedRsa);
        var rawCek = RandomNumberGenerator.GetBytes(32);
        var encryptedCek = provider.EncryptColumnEncryptionKey("test/key1", "RSA_OAEP", rawCek);
        var cekHex = "0x" + Convert.ToHexString(encryptedCek);

        var dbName = $"AeDb_{Guid.NewGuid():N}";
        var csPlain = _fx.ConnectionString("master", encrypt: true, pooling: false);
        await using (var setup = new SqlConnection(csPlain))
        {
            await setup.OpenAsync();
            await using var cmd = setup.CreateCommand();
            cmd.CommandText = $"""
                CREATE DATABASE [{dbName}];
                USE [{dbName}];
                CREATE COLUMN MASTER KEY CmkTest WITH (
                    KEY_STORE_PROVIDER_NAME = N'{TestRsaKeyStoreProvider.ProviderName}',
                    KEY_PATH = N'test/key1'
                );
                CREATE COLUMN ENCRYPTION KEY CekTest WITH VALUES (
                    COLUMN_MASTER_KEY = CmkTest,
                    ALGORITHM = N'RSA_OAEP',
                    ENCRYPTED_VALUE = {cekHex}
                );
                CREATE TABLE dbo.Patients (
                    Id INT NOT NULL PRIMARY KEY,
                    SSN NVARCHAR(20) COLLATE Latin1_General_BIN2 ENCRYPTED WITH (
                        COLUMN_ENCRYPTION_KEY = CekTest,
                        ENCRYPTION_TYPE = DETERMINISTIC,
                        ALGORITHM = 'AEAD_AES_256_CBC_HMAC_SHA_256'
                    ) NOT NULL,
                    Notes NVARCHAR(100) ENCRYPTED WITH (
                        COLUMN_ENCRYPTION_KEY = CekTest,
                        ENCRYPTION_TYPE = RANDOMIZED,
                        ALGORITHM = 'AEAD_AES_256_CBC_HMAC_SHA_256'
                    ) NOT NULL
                );
                """;
            await cmd.ExecuteNonQueryAsync();
        }

        // Insert & query through client with Column Encryption Setting=Enabled.
        var csAe = _fx.ConnectionString(dbName, encrypt: true, pooling: false)
            + "Column Encryption Setting=Enabled;";
        await using (var aeConn = new SqlConnection(csAe))
        {
            await aeConn.OpenAsync();
            await using (var ins = aeConn.CreateCommand())
            {
                ins.CommandText = "INSERT INTO dbo.Patients (Id, SSN, Notes) VALUES (@id, @ssn, @notes);";
                ins.Parameters.Add(new SqlParameter("@id", SqlDbType.Int) { Value = 1 });
                ins.Parameters.Add(new SqlParameter("@ssn", SqlDbType.NVarChar, 20) { Value = "123-45-6789" });
                ins.Parameters.Add(new SqlParameter("@notes", SqlDbType.NVarChar, 100) { Value = "Confidential diagnosis" });
                Assert.Equal(1, await ins.ExecuteNonQueryAsync());
            }

            // Deterministic equality filter + full client-side decryption
            await using (var sel = aeConn.CreateCommand())
            {
                sel.CommandText = "SELECT Id, SSN, Notes FROM dbo.Patients WHERE SSN = @ssn;";
                sel.Parameters.Add(new SqlParameter("@ssn", SqlDbType.NVarChar, 20) { Value = "123-45-6789" });
                await using var rdr = await sel.ExecuteReaderAsync();
                Assert.True(await rdr.ReadAsync());
                Assert.Equal(1, rdr.GetInt32(0));
                Assert.Equal("123-45-6789", rdr.GetString(1));
                Assert.Equal("Confidential diagnosis", rdr.GetString(2));
                Assert.False(await rdr.ReadAsync());
            }

            async Task<int> Run(string sql, string ssn)
            {
                await using var cmd = aeConn.CreateCommand();
                cmd.CommandText = sql;
                cmd.Parameters.Add(new SqlParameter("@ssn", SqlDbType.NVarChar, 20) { Value = ssn });
                return Convert.ToInt32(await cmd.ExecuteScalarAsync());
            }
            Assert.Equal(1, await Run("SELECT COUNT(*) FROM dbo.Patients p WHERE p.SSN IN (@ssn);", "123-45-6789"));
            Assert.Equal(0, await Run("SELECT COUNT(*) FROM dbo.Patients p WHERE p.SSN = @ssn;", "other"));
            Assert.Equal(1, await Run("UPDATE dbo.Patients SET Id = 1 WHERE SSN = @ssn; SELECT @@ROWCOUNT;", "123-45-6789"));
            Assert.Equal(0, await Run("DELETE dbo.Patients WHERE SSN = @ssn; SELECT @@ROWCOUNT;", "other"));
        }

        // Raw non-AE connection must see opaque ciphertext bytes, NEVER plaintext strings!
        var csRaw = _fx.ConnectionString(dbName, encrypt: true, pooling: false);
        await using (var rawConn = new SqlConnection(csRaw))
        {
            await rawConn.OpenAsync();
            await using var sel = rawConn.CreateCommand();
            sel.CommandText = "SELECT SSN, Notes FROM dbo.Patients WHERE Id = 1;";
            await using var rdr = await sel.ExecuteReaderAsync();
            Assert.True(await rdr.ReadAsync());
            var ssnBytes = (byte[])rdr.GetValue(0);
            var notesBytes = (byte[])rdr.GetValue(1);
            Assert.True(ssnBytes.Length >= 32, $"Expected ciphertext bytes for SSN, got {ssnBytes.Length}");
            Assert.True(notesBytes.Length >= 32, $"Expected ciphertext bytes for Notes, got {notesBytes.Length}");
            Assert.DoesNotContain("123-45-6789", Encoding.Unicode.GetString(ssnBytes));
            Assert.DoesNotContain("Confidential diagnosis", Encoding.Unicode.GetString(notesBytes));
        }
    }
}
