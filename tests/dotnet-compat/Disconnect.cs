using Microsoft.Data.SqlClient;
using System.Net;
using System.Net.Sockets;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    // Lose transport without disposing SqlTransaction or sending ATTENTION.
    // Relay bytes unchanged, including the encrypted login and SMP frames.
    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task DisconnectDuringActiveTransaction(bool mars)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"Lost{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var owner = new SqlConnection(connectionString);
            await owner.OpenAsync();
            if (reference) await VerifyReference(owner);
            var settings = new SqlConnectionStringBuilder(connectionString)
            {
                Pooling = false, MultipleActiveResultSets = mars, ConnectRetryCount = 0
            };
            var address = settings.DataSource.Split(',');
            using var upstream = new TcpClient();
            await upstream.ConnectAsync(address[0], address.Length > 1 ? int.Parse(address[1]) : 1433);
            using var listener = new TcpListener(IPAddress.Loopback, 0);
            listener.Start();
            settings.DataSource = $"127.0.0.1,{((IPEndPoint)listener.LocalEndpoint).Port}";
            await using var client = new SqlConnection(settings.ConnectionString);
            var opening = client.OpenAsync();
            using var downstream = await listener.AcceptTcpClientAsync().WaitAsync(TimeSpan.FromSeconds(10));
            listener.Stop();
            using var stop = new CancellationTokenSource();
            var forwarded = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
            var armed = false;
            async Task Pump(NetworkStream source, NetworkStream target, bool outbound)
            {
                var buffer = new byte[16384];
                try
                {
                    while (true)
                    {
                        int n = await source.ReadAsync(buffer, stop.Token);
                        if (n == 0) break;
                        await target.WriteAsync(buffer.AsMemory(0, n), stop.Token);
                        if (outbound && Volatile.Read(ref armed)) forwarded.TrySetResult();
                    }
                }
                catch (Exception e) when (stop.IsCancellationRequested &&
                    e is OperationCanceledException or IOException or ObjectDisposedException) { }
            }
            var pumps = Task.WhenAll(Pump(downstream.GetStream(), upstream.GetStream(), true),
                                     Pump(upstream.GetStream(), downstream.GetStream(), false));
            await opening;
            await Execute(owner, $"CREATE TABLE dbo.{name}(id int IDENTITY(1,1), v int, rv rowversion)");
            try
            {
                using var tx = client.BeginTransaction();
                await using var prior = new SqlCommand(
                    $"INSERT dbo.{name}(v) VALUES(7); SELECT id,rv FROM dbo.{name}", client, tx);
                byte[] first;
                await using (var rows = await prior.ExecuteReaderAsync())
                {
                    Assert.True(await rows.ReadAsync());
                    events.Add(rows.GetInt32(0));
                    first = rows.GetFieldValue<byte[]>(1);
                    Assert.Equal(8, first.Length);
                    Assert.False(await rows.ReadAsync());
                }

                await using var wait = new SqlCommand("WAITFOR DELAY '00:00:02'", client, tx);
                Volatile.Write(ref armed, true);
                var work = wait.ExecuteNonQueryAsync();
                await forwarded.Task.WaitAsync(TimeSpan.FromSeconds(5));
                await Task.Delay(100);
                Assert.False(work.IsCompleted);
                stop.Cancel();
                upstream.Client.LingerState = new LingerOption(true, 0);
                upstream.Close();
                downstream.Close();
                await pumps;
                await Assert.ThrowsAsync<SqlException>(() => work.WaitAsync(TimeSpan.FromSeconds(10)));

                // The next writer must observe both rollback and the allocated
                // counters. Do not assume the socket and engine terminate together.
                await using var write = new SqlCommand($"INSERT dbo.{name}(v) VALUES(9)", owner);
                events.Add(await write.ExecuteNonQueryAsync());
                await using var select = new SqlCommand($"SELECT id,v,rv FROM dbo.{name} ORDER BY id", owner);
                await using var result = await select.ExecuteReaderAsync();
                while (await result.ReadAsync())
                {
                    var token = result.GetFieldValue<byte[]>(2);
                    Assert.Equal(8, token.Length);
                    events.Add((result.GetInt32(0), result.GetInt32(1), token.AsSpan().SequenceCompareTo(first) > 0));
                }
                log.WriteLine(string.Join(Environment.NewLine, events));
                return events;
            }
            finally
            {
                stop.Cancel();
                upstream.Close();
                downstream.Close();
                await pumps;
                await Execute(owner, $"DROP TABLE dbo.{name}");
            }
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false,pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
