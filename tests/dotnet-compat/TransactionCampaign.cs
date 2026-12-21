using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    // Each transfer is balanced. Only the inner commit changes transaction
    // depth. Rolling back to a mark must undo every later posting.
    private record Transfer(int From, int To, int Amount, bool Nested)
    {
        public string Sql()
        {
            string debit = $"UPDATE #Accounts SET Balance=Balance-{Amount} WHERE Id={From};";
            string credit = $"UPDATE #Accounts SET Balance=Balance+{Amount} WHERE Id={To};";
            return Nested ? $"BEGIN TRAN; {debit} {credit} COMMIT;" : debit + credit;
        }
    }

    private static async Task<(int, int, int, int)[]> ObserveAccounts(SqlConnection conn)
    {
        await using var cmd = new SqlCommand(
            "SELECT Id,Balance,@@TRANCOUNT,XACT_STATE() FROM #Accounts ORDER BY Id",conn);
        await using var reader = await cmd.ExecuteReaderAsync();
        var rows = new List<(int,int,int,int)>();
        while (await reader.ReadAsync())
            rows.Add((reader.GetInt32(0), reader.GetInt32(1), reader.GetInt32(2),
                Convert.ToInt32(reader.GetValue(3))));
        return rows.ToArray();
    }

    private static async Task<string?> TransferDifference(SqlConnection conn, Transfer[] transfers, bool commit)
    {
        await Execute(conn, "DELETE FROM #Accounts; INSERT #Accounts VALUES(1,100),(2,100),(3,100); BEGIN TRAN");
        int[] initial = [100,100,100];
        var balances = initial.ToArray();
        int[] saved = [];
        async Task<bool> Matches(int[] expected, int depth)
        {
            var rows = await ObserveAccounts(conn);
            var standalone = await ReadApplyRows(conn, "SELECT @@TRANCOUNT AS d,XACT_STATE() AS s");
            return standalone.Rows == $"[[{depth},{depth}]]" &&
                rows.SequenceEqual(expected.Select((balance,i) => (i+1,balance,depth,1)));
        }
        string? error = null;
        bool ready = false;
        try
        {
            for (int i=0; i<=transfers.Length; i++)
            {
                if (i == transfers.Length/2)
                {
                    await Execute(conn,"SAVE TRAN mark");
                    saved = balances.ToArray();
                }
                if (i == transfers.Length) break;
                var t = transfers[i];
                int changed = await Execute(conn,t.Sql());
                if (changed != 2) { error = "affected rows"; break; }
                balances[t.From-1] -= t.Amount;
                balances[t.To-1] += t.Amount;
                if (!await Matches(balances,1)) { error = "open transaction"; break; }
            }
            if (error == null)
            {
                await Execute(conn,"ROLLBACK TRAN mark");
                if (!await Matches(saved,1)) error = "savepoint";
                else ready = true;
            }
        }
        finally
        {
            await Execute(conn, commit && ready ? "COMMIT" : "ROLLBACK");
        }
        if (error != null) return error;
        return await Matches(commit ? saved : initial,0) ? null : "final state";
    }

    [Theory]
    [InlineData(1289)]
    [InlineData(2027)]
    [InlineData(4111)]
    public async Task TransferSchedules(int seed)
    {
        var random = new Random(seed);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        const string setup = "CREATE TABLE #Accounts(Id INT PRIMARY KEY, Balance INT NOT NULL)";
        await Execute(local,setup);
        if (reference != null)
        {
            await OpenArithmeticReference(reference);
            await Execute(reference,setup);
        }
        for (int trial=0; trial<8; trial++)
        {
            bool commit = trial % 2 == 0;
            var transfers = Enumerable.Range(0,random.Next(3,9)).Select(_ => {
                int from = random.Next(1,4);
                return new Transfer(from, (from-1+random.Next(1,3))%3+1,random.Next(1,20),random.Next(2)==1);
            }).ToArray();
            if (reference != null)
                Assert.Null(await TransferDifference(reference,transfers,commit));
            string? error = await TransferDifference(local,transfers,commit);
            if (error == null) continue;
            for (int i=0; i<transfers.Length;)
            {
                var candidate = transfers.Where((_,j) => i!=j).ToArray();
                if (await TransferDifference(local,candidate,commit) == error) { transfers=candidate; i=0; }
                else i++;
            }
            Assert.Fail($"seed={seed} trial={trial} commit={commit} {error} mark before {transfers.Length/2}\n"
                + string.Join("\n",transfers.Select(t => t.Sql())));
        }
    }

    private static async Task ContendedWrite(SqlConnection owner, SqlConnection contender, List<string> events)
    {
        await Execute(owner, "CREATE TABLE Contention(Id INT PRIMARY KEY, V INT); INSERT Contention VALUES(1,10)");
        await Execute(contender,"SET LOCK_TIMEOUT 150");
        foreach (bool commit in new[] { false, true })
        {
            await Execute(owner, "BEGIN TRAN; UPDATE Contention SET V=V+5 WHERE Id=1");
            try
            {
                var error = await Assert.ThrowsAsync<SqlException>(() =>
                    Execute(contender,"UPDATE Contention SET V=V+100 WHERE Id=1"));
                Assert.True(error.Number == 1222,error.ToString());
                events.Add(System.Text.Json.JsonSerializer.Serialize(new { error.Number, error.Class, error.State }));
            }
            finally
            {
                await Execute(owner,commit ? "COMMIT" : "ROLLBACK");
            }
            Assert.Equal(1,await Execute(contender,"UPDATE Contention SET V=V+1 WHERE Id=1"));
            await using var read = new SqlCommand("SELECT V,@@TRANCOUNT,XACT_STATE() FROM Contention WHERE Id=1",contender);
            await using var reader = await read.ExecuteReaderAsync();
            Assert.True(await reader.ReadAsync());
            Assert.Equal(commit ? 17 : 11,reader.GetInt32(0));
            Assert.Equal(0,reader.GetInt32(1));
            Assert.Equal(1,Convert.ToInt32(reader.GetValue(2)));
            events.Add(System.Text.Json.JsonSerializer.Serialize(Enumerable.Range(0,3).Select(i=>Cell(reader,i))));
            Assert.False(await reader.ReadAsync());
            await reader.CloseAsync();
            Assert.Equal("[[0,0]]", (await ReadApplyRows(contender, "SELECT @@TRANCOUNT AS d,XACT_STATE() AS s")).Rows);
        }
    }
}
