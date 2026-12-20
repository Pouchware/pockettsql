using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    private static async Task QuantifierCampaign(SqlConnection conn, List<string> events)
    {
        await Execute(conn, """
            CREATE TABLE dbo.Candidates(id INT PRIMARY KEY, bucket INT, amount INT NULL);
            CREATE TABLE dbo.Offers(id INT PRIMARY KEY, bucket INT, amount INT NULL);
            """);
        foreach (int seed in new[] { 4373, 4567, 11351 })
        {
            var rng = new Random(seed);
            int?[] candidates = [null,-1,0,1,2,3];
            int?[][] buckets = [
                [],[null],[null,null],[-1,0,1],[null,1],[null,1,1,2],
                .. Enumerable.Range(0,6).Select(_=>Enumerable.Range(0,8)
                    .Select(_=>rng.Next(3)==0 ? (int?)null : rng.Next(-1,4)).ToArray())
            ];
            static string Literal(int? n) => n?.ToString(System.Globalization.CultureInfo.InvariantCulture) ?? "NULL";
            var probes = buckets.SelectMany((_,b)=>candidates.Select(n=>(b,n))).ToArray();
            var input = probes.Select((p,i)=>$"({i},{p.b},{Literal(p.n)})");
            var offers = buckets.SelectMany((rows,b)=>rows.Select(n=>(b,n)))
                .Select((p,i)=>$"({i},{p.b},{Literal(p.n)})");
            await Execute(conn,"DELETE FROM dbo.Candidates; DELETE FROM dbo.Offers");
            await Execute(conn,"INSERT dbo.Candidates VALUES "+string.Join(",",input));
            await Execute(conn,"INSERT dbo.Offers VALUES "+string.Join(",",offers));
            foreach (string op in new[] {"=","<>","<",">","<=",">="})
            foreach (bool all in new[] {false,true})
            {
                string quantifier = all ? "ALL" : "ANY";
                string cmp = $"c.amount {op} {quantifier} (SELECT o.amount FROM dbo.Offers o WHERE o.bucket=c.bucket)";
                string sql = $"SELECT c.id, CASE WHEN {cmp} THEN 1 WHEN NOT ({cmp}) THEN 0 ELSE -1 END AS truth FROM dbo.Candidates c ORDER BY c.id";
                await using var cmd = new SqlCommand(sql,conn);
                await using var reader = await cmd.ExecuteReaderAsync();
                int index = 0;
                var truth = new List<int>();
                while (await reader.ReadAsync())
                {
                    Assert.Equal(index,reader.GetInt32(0));
                    var (b,x) = probes[index++];
                    var comparisons = buckets[b].Select(y => {
                        if (x==null || y==null) return -1;
                        bool match = op switch {
                            "=" => x==y, "<>" => x!=y, "<" => x<y, ">" => x>y,
                            "<=" => x<=y, ">=" => x>=y, _=>throw new InvalidOperationException()
                        };
                        return match ? 1 : 0;
                    }).ToArray();
                    int decisive = all ? 0 : 1;
                    int expected = comparisons.Contains(decisive) ? decisive :
                        comparisons.Contains(-1) ? -1 : 1-decisive;
                    int actual = reader.GetInt32(1);
                    Assert.True(expected==actual,
                        $"seed {seed} {Literal(x)} {op} {quantifier} [{string.Join(",",buckets[b].Select(Literal))}] expected {expected} got {actual}");
                    truth.Add(actual);
                }
                Assert.Equal(probes.Length,index);
                events.Add(System.Text.Json.JsonSerializer.Serialize(new {seed,op,quantifier,truth}));
            }
        }
    }
}
