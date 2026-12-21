using Microsoft.Data.SqlClient;
using System.Buffers.Binary;
using System.Net;
using System.Net.Sockets;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    public enum Cut { Active, PartialHeader, PartialBody, LostReply }

    [Theory]
    [InlineData(false, Cut.PartialHeader)]
    [InlineData(false, Cut.PartialBody)]
    [InlineData(false, Cut.LostReply)]
    [InlineData(true, Cut.PartialHeader)]
    [InlineData(true, Cut.PartialBody)]
    [InlineData(true, Cut.LostReply)]
    public Task DisconnectDuringCommit(bool mars, Cut cut) => CheckTransport(mars, cut);

    // Lose transport without disposing SqlTransaction or sending ATTENTION.
    // Relay bytes unchanged, including the encrypted login and SMP frames.
    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public Task DisconnectDuringActiveTransaction(bool mars) => CheckTransport(mars, Cut.Active);

    private async Task CheckTransport(bool mars, Cut cut)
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
            // Inspect framing only in the local commit tests, after login.
            if (cut != Cut.Active) settings.Encrypt = SqlConnectionEncryptOption.Optional;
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
            var commitSent = false;
            async Task Gate(NetworkStream source, NetworkStream target, bool outbound, byte[] initial, int count)
            {
                // TCP reads need not line up with either TDS packets or SMP frames.
                var pending = new List<byte>(initial.AsSpan(0, count).ToArray());
                var header = mars ? 16 : 8;
                async Task Fill(int size)
                {
                    if (pending.Count >= size) return;
                    var extra = new byte[size - pending.Count];
                    await source.ReadExactlyAsync(extra, stop.Token);
                    pending.AddRange(extra);
                }
                while (true)
                {
                    await Fill(header);
                    var h = pending.GetRange(0, header).ToArray();
                    if (mars) Assert.Equal(0x53, h[0]);
                    var length = mars ? BinaryPrimitives.ReadInt32LittleEndian(h.AsSpan(4))
                                      : BinaryPrimitives.ReadUInt16BigEndian(h.AsSpan(2));
                    Assert.InRange(length, header, 65536 + header);
                    await Fill(length);
                    var frame = pending.GetRange(0, length).ToArray();
                    pending.RemoveRange(0, length);
                    if (mars && (h[1] & 8) == 0)
                    {
                        await target.WriteAsync(frame, stop.Token);
                        continue;
                    }
                    Assert.Equal(outbound ? 0x0e : 0x04, frame[mars ? 16 : 0]);
                    if (outbound)
                    {
                        if (cut == Cut.LostReply)
                        {
                            Volatile.Write(ref commitSent, true);
                            await target.WriteAsync(frame, stop.Token);
                            return;
                        }
                        int bytes = cut == Cut.PartialHeader ? header - 1 : length - 1;
                        await target.WriteAsync(frame.AsMemory(0, bytes), stop.Token);
                    }
                    // The response (or last request byte) never reaches its peer.
                    forwarded.TrySetResult();
                    return;
                }
            }
            async Task Pump(NetworkStream source, NetworkStream target, bool outbound)
            {
                var buffer = new byte[16384];
                try
                {
                    while (true)
                    {
                        int n = await source.ReadAsync(buffer, stop.Token);
                        if (n == 0) break;
                        if (cut != Cut.Active && (outbound ? Volatile.Read(ref armed) : Volatile.Read(ref commitSent)))
                        {
                            await Gate(source, target, outbound, buffer, n);
                            return;
                        }
                        await target.WriteAsync(buffer.AsMemory(0, n), stop.Token);
                        if (cut == Cut.Active && outbound && Volatile.Read(ref armed)) forwarded.TrySetResult();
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
                Task work = cut == Cut.Active ? wait.ExecuteNonQueryAsync() : Task.Run(tx.Commit);
                await forwarded.Task.WaitAsync(TimeSpan.FromSeconds(5));
                await Task.Delay(100);
                Assert.False(work.IsCompleted);
                stop.Cancel();
                upstream.Client.LingerState = new LingerOption(true, 0);
                upstream.Close();
                downstream.Close();
                await pumps;
                var failure = await Assert.ThrowsAsync<SqlException>(() => work.WaitAsync(TimeSpan.FromSeconds(10)));
                foreach (SqlError diagnostic in failure.Errors)
                    events.Add((diagnostic.Number, diagnostic.Class, diagnostic.State));

                // Losing the COMMIT response is not evidence of rollback.
                // Observe durable rows and allocations from a different connection.
                await using var write = new SqlCommand($"INSERT dbo.{name}(v) VALUES(9)", owner);
                events.Add(await write.ExecuteNonQueryAsync());
                await using var select = new SqlCommand($"SELECT id,v,rv FROM dbo.{name} ORDER BY id", owner);
                await using var result = await select.ExecuteReaderAsync();
                int surviving = 0;
                while (await result.ReadAsync())
                {
                    surviving++;
                    var token = result.GetFieldValue<byte[]>(2);
                    Assert.Equal(8, token.Length);
                    events.Add((result.GetInt32(0), result.GetInt32(1), Math.Sign(token.AsSpan().SequenceCompareTo(first))));
                }
                Assert.Equal(cut == Cut.LostReply ? 2 : 1, surviving);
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
