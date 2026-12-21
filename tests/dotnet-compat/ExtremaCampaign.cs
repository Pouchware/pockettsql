using System.Data.Common;
using System.Data.SqlTypes;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(2633)]
    [InlineData(4099)]
    [InlineData(8311)]
    public async Task ExtremaCampaign(int seed)
    {
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false, pooling:false));
        await local.OpenAsync();
        await using var reference = ReferenceConnection() is string cs ? new SqlConnection(cs) : null;
        if (reference != null)
        {
            await reference.OpenAsync();
            await VerifyReference(reference);
            if (Environment.GetEnvironmentVariable("MSSQL_ORACLE_VERSION") is "2016" or "2017" or "2019")
            {
                log.WriteLine("GREATEST and LEAST require SQL Server 2022 or later. Local checks only.");
                await reference.CloseAsync();
            }
        }
        var random = new Random(seed);
        for (int trial=0;trial<20;trial++)
        {
            var values = new List<(Guid Key, int Number)>();
            for (int i=0;i<8;i++)
            {
                var bytes = new byte[16];
                random.NextBytes(bytes);
                values.Add((new Guid(bytes), random.Next(1, i%2==0 ? 10 : 100000)));
            }
            static string Query(List<(Guid Key, int Number)> data)
            {
                var guids = string.Join(",", data.Select(v=>$"CAST('{v.Key:D}' AS UNIQUEIDENTIFIER)"));
                var numbers = string.Join(",", data.Select(v=>v.Number));
                var text = string.Join(",", data.Select(v=>$"CAST('{v.Number}' AS VARCHAR(8))"));
                return $"""
                    SELECT GREATEST(NULL,{guids}) AS high_key, LEAST({guids},NULL) AS low_key,
                           GREATEST({numbers}) AS high_number, LEAST({numbers}) AS low_number,
                           GREATEST({text}) AS high_text, LEAST({text}) AS low_text
                    """;
            }
            static async Task<(string Values,string Schema)> Read(SqlConnection connection, string sql)
            {
                await using var cmd = new SqlCommand(sql,connection);
                await using var reader = await cmd.ExecuteReaderAsync();
                var schema = reader.GetColumnSchema().Select(c=>new {
                    c.ColumnName,c.DataTypeName,c.ColumnSize,c.AllowDBNull,c.NumericPrecision,c.NumericScale
                }).ToArray();
                Assert.True(await reader.ReadAsync());
                var cells = Enumerable.Range(0,reader.FieldCount).Select(i=>Cell(reader,i)).ToArray();
                Assert.False(await reader.ReadAsync());
                return (JsonSerializer.Serialize(cells),JsonSerializer.Serialize(schema));
            }
            async Task<string?> Difference(List<(Guid Key,int Number)> data)
            {
                var sql = Query(data);
                var sorted = data.Select(v=>new SqlGuid(v.Key)).Order().ToArray();
                var strings = data.Select(v=>v.Number.ToString(System.Globalization.CultureInfo.InvariantCulture))
                    .Order(StringComparer.Ordinal).ToArray();
                var expected = JsonSerializer.Serialize(new object[] {
                    sorted[^1].Value, sorted[0].Value,data.Max(v=>v.Number),data.Min(v=>v.Number),strings[^1],strings[0]
                });
                var result = await Read(local,sql);
                if (result.Values!=expected) return $"model {expected} local {result.Values}";
                if (reference?.State==System.Data.ConnectionState.Open)
                {
                    var oracle = await Read(reference,sql);
                    if (oracle!=result) return $"SQL Server {oracle} local {result}";
                }
                return null;
            }
            var error = await Difference(values);
            if (error==null) continue;
            for (int i=values.Count-1;i>=0 && values.Count>1;i--)
            {
                var reduced = values.ToList();
                reduced.RemoveAt(i);
                var difference = await Difference(reduced);
                if (difference==null) continue;
                values = reduced;
                error = difference;
            }
            Assert.Fail($"Extrema seed {seed} trial {trial}: {error}\n{Query(values)}");
        }
    }
}

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task ExtremaDecimalScale()
    {
        const string sql = """
            SELECT GREATEST(CAST(1.1 AS DECIMAL(38,1)), CAST(2.22 AS DECIMAL(38,2))) AS hi,
                   LEAST(CAST(1.11 AS DECIMAL(38,2)), CAST(1.2 AS DECIMAL(38,1))) AS lo,
                   GREATEST(CAST(1 AS MONEY), CAST(2.2 AS DECIMAL(20,1))) AS money_result
            """;
        static async Task<string> Check(SqlConnection conn)
        {
            await using var cmd = new SqlCommand(sql,conn);
            await using var reader = await cmd.ExecuteReaderAsync();
            Assert.True(await reader.ReadAsync());
            Assert.Equal(2.2m,reader.GetDecimal(0));
            Assert.Equal(1.1m,reader.GetDecimal(1));
            Assert.Equal(2.2000m,reader.GetDecimal(2));
            var schema = reader.GetColumnSchema().Select(c=>new {
                c.ColumnName,c.DataTypeName,c.NumericPrecision,c.NumericScale
            }).ToArray();
            Assert.Equal(1,schema[0].NumericScale);
            Assert.Equal(38,schema[0].NumericPrecision);
            Assert.Equal(1,schema[1].NumericScale);
            Assert.Equal(38,schema[1].NumericPrecision);
            Assert.Equal(4,schema[2].NumericScale);
            Assert.Equal(23,schema[2].NumericPrecision);
            return JsonSerializer.Serialize(new {schema, values=Enumerable.Range(0,3).Select(i=>Cell(reader,i))});
        }
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await Check(local);
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        if (Environment.GetEnvironmentVariable("MSSQL_ORACLE_VERSION") is "2022" or "2025")
            Assert.Equal(await Check(reference),actual);
    }
}
