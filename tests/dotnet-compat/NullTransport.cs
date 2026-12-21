using System.Data.Common;
using System.Text.Json;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Fact]
    public async Task NullTransport()
    {
        async Task<string[]> Read(SqlConnection connection)
        {
            var events = new List<string>();
            var temporalProperties =
                from scale in Enumerable.Range(0, 8)
                let inputs = new[] { ("time", "12:00"), ("datetime2", "2025-01-01"), ("datetimeoffset", "2025-01-01") }
                let properties = from input in inputs
                                 from prop in new[] { "Precision", "Scale", "TotalBytes" }
                                 select $"SQL_VARIANT_PROPERTY(CAST('{input.Item2}' AS {input.Item1}({scale})),'{prop}')"
                select "SELECT " + string.Join(",", properties);
            foreach (var query in new[] {
                "SELECT CAST(CAST(N'{\"t\":\"INT\",\"v\":\"47\"}' AS sql_variant) AS nvarchar(80)),CAST(SQL_VARIANT_PROPERTY(CAST(N'{\"t\":\"INT\",\"v\":\"47\"}' AS sql_variant),'BaseType') AS nvarchar(30)),CAST(SQL_VARIANT_PROPERTY(CAST(1 AS smallint),'BaseType') AS nvarchar(30)),CAST(SQL_VARIANT_PROPERTY(CAST('abc' AS varchar(50)),'MaxLength') AS int)",
                "SELECT CAST(0x00FF41 AS sql_variant),CAST(CAST(0x00FF41 AS sql_variant) AS varbinary(8)),CAST(CAST(CAST(N'{\"t\":\"INT\",\"v\":\"47\"}' AS sql_variant) AS sql_variant) AS nvarchar(80))",
                "SELECT SQL_VARIANT_PROPERTY(47,'BaseType'),SQL_VARIANT_PROPERTY(47,'TotalBytes'),SQL_VARIANT_PROPERTY(CAST('abc' AS varchar(20)),'TotalBytes'),SQL_VARIANT_PROPERTY(0x00FF41,'TotalBytes'),SQL_VARIANT_PROPERTY(CAST(1.23 AS decimal(6,2)),'TotalBytes'),SQL_VARIANT_PROPERTY(N'abc','TotalBytes')",
                "SELECT DATALENGTH(CAST(47 AS sql_variant)),DATALENGTH(CAST(N'abc' AS sql_variant)),DATALENGTH(CAST(0x00FF41 AS sql_variant)),SQL_VARIANT_PROPERTY(CAST(1 AS decimal(38,2)), 'MaxLength'), SQL_VARIANT_PROPERTY(CAST(1 AS decimal(38,2)), 'TotalBytes'), SQL_VARIANT_PROPERTY(CAST(1 AS decimal(38,2)), 'Precision')",
                "CREATE TABLE #Variants (s sql_variant,b sql_variant,n sql_variant); INSERT #Variants VALUES (N'{\"t\":\"INT\",\"v\":\"47\"}',0x00FF41,CAST(1.23 AS decimal(38,2))); SELECT s,b,n,SQL_VARIANT_PROPERTY(s,'BaseType'),SQL_VARIANT_PROPERTY(b,'TotalBytes'),SQL_VARIANT_PROPERTY(n,'MaxLength'),DATALENGTH(s),DATALENGTH(b),DATALENGTH(n) FROM #Variants; DROP TABLE #Variants",
                "SELECT CAST(CAST(123456789012345678901234567890.12345678 AS decimal(38,8)) AS sql_variant), CAST(CAST(1 AS smallint) AS sql_variant), CAST(CAST(1 AS bigint) AS sql_variant), CAST(CAST(1 AS tinyint) AS sql_variant), CAST(CAST(1 AS bit) AS sql_variant)",
                "SELECT CAST(CAST('20251101' AS date) AS sql_variant),CAST(CAST('2025-11-01T01:02:03.1234567' AS datetime2(7)) AS sql_variant),CAST(CAST('01:02:03.123' AS time(3)) AS sql_variant),CAST(CAST('2025-11-01T01:02:03.1234567+03:00' AS datetimeoffset(7)) AS sql_variant)",
                "SELECT TRY_CONVERT(bit,'9223372036854775808'),TRY_CONVERT(bit,'99999999999999999999999999999999999999999'),TRY_CONVERT(bit,'+'),TRY_CONVERT(bit,'-'),TRY_CONVERT(bit,'+2'),TRY_CONVERT(bit,'-0'),TRY_CONVERT(bit,'  TRUE  '),TRY_CONVERT(bit,'1.0'),TRY_CONVERT(bit,'1e2'),TRY_CONVERT(bit,'-00000000000000000000000000000000000000000000000000000')",
                "SELECT TRY_CONVERT(bit,CHAR(9)+'1'),TRY_CONVERT(bit,'1'+CHAR(9)),TRY_CONVERT(bit,CHAR(9)),TRY_CONVERT(bit,'+   2'),TRY_CONVERT(bit,'-  00'),TRY_CONVERT(bit,'  '),TRY_CONVERT(bit,'1 0')",
                "SELECT ISNULL(CAST(NULL AS bit),'2'),ISNULL(CAST(NULL AS bit),'-1'),CAST(0.1 AS bit),CAST(-0.1 AS bit),CAST(0.0 AS bit)",
                "SELECT ISNULL(CAST(NULL AS decimal(6,2)),1.239),ISNULL(CAST(NULL AS decimal(6,2)),1.239)*1000,ISNULL(CAST(NULL AS decimal(6,2)),1.239)+1",
                "SELECT TOP (1) COALESCE(x,1),COALESCE(1,x),COALESCE(x,x),ISNULL(x,x),ISNULL(x,1),ISNULL(1,x),COALESCE(x,NULL,1),ISNULL(x,NULL) FROM (VALUES(CAST(NULL AS int)),(2)) t(x) ORDER BY x",
                "SELECT ISNULL(NULL,NULL),ISNULL(NULL,1),COALESCE(NULL,1),COALESCE(1,NULL),COALESCE(CAST(NULL AS INT),1)",
                "SELECT ISNULL(1,'bad'),ISNULL(CAST(NULL AS VARCHAR(2)),'abcd'),ISNULL(CAST(NULL AS decimal(6,2)),-1.235)*1000,ISNULL(CAST(NULL AS binary(3)),258)",
                "SELECT COALESCE(CAST(NULL AS decimal(6,2)),'1.239')*1000, (CASE WHEN x=1 THEN '1.239' ELSE CAST(1 AS decimal(6,2)) END)*1000, IIF(x=1,'1.239',CAST(1 AS decimal(6,2)))*1000 FROM (VALUES (1)) t(x)",
                "SELECT CAST(COALESCE(CAST(NULL AS decimal(38,2)),CAST(1.239 AS decimal(6,3))) AS decimal(8,4)), CAST(IIF(x=1,CAST(-1.235 AS decimal(6,3)),CAST(0 AS decimal(38,2))) AS decimal(8,4)), CAST(CASE WHEN x=1 THEN CAST(2 AS decimal(6,2)) ELSE 'bad' END AS decimal(8,4)) FROM (VALUES (1)) t(x)",
                "SELECT NULLIF(1,'1'), NULLIF('01',1), NULLIF('02',1), NULLIF('a' COLLATE SQL_Latin1_General_CP1_CI_AS,'A'), NULLIF('a','a '), NULLIF('1','01'); SELECT CASE WHEN 1 IN ('1','2') THEN 1 ELSE 0 END, CASE WHEN '02' IN (1,2) THEN 1 ELSE 0 END, CASE WHEN 2 BETWEEN '1' AND '3' THEN 1 ELSE 0 END, CASE '01' WHEN 1 THEN 1 ELSE 0 END",
                "SELECT CONVERT(VARCHAR(20), CAST('abc' AS BINARY(5)),2), CONVERT(VARCHAR(20),CAST(N'A' AS VARBINARY(5)),2), CONVERT(VARCHAR(20),CAST(258 AS BINARY(1)),2),CONVERT(VARCHAR(20),CAST(258 AS VARBINARY(8)),2), CONVERT(VARCHAR(20), CONVERT(BINARY(4),'0x41FF',1),2), CONVERT(VARCHAR(20),CONVERT(VARBINARY(3),'41424344',2),2), TRY_CONVERT(VARBINARY(8),'bad',2), TRY_CONVERT(VARBINARY(8),'0xFF',2)",
                "SELECT NULLIF(0,1),NULLIF(255,1),NULLIF(256,1),NULLIF(32767,1),NULLIF(32768,1),NULLIF(-1,1),NULLIF(-32768,1),NULLIF(-32769,1)",
                "SELECT NULLIF(1,2),NULLIF(1,1+1),NULLIF(1,CAST(2 AS int)),NULLIF(1,1/2),NULLIF(1,NULL),NULLIF(0,''),NULLIF(255,256)",
                "SELECT NULLIF(CAST(1 AS int),2),NULLIF(1+1,1),NULLIF(1,v) FROM (VALUES(2)) t(v)",
                "SELECT 'N','NU','NUL','NULL','0xNULL',CAST(NULL AS VARCHAR(1)),CAST(NULL AS VARBINARY(5)),0x"
            }.Concat(temporalProperties))
            {
                await using var cmd = new SqlCommand(query,connection);
                await using var reader = await cmd.ExecuteReaderAsync();
                do
                {
                    var columns = reader.GetColumnSchema().Select(c => new {
                        c.ColumnName,c.DataTypeName,c.ColumnSize,c.AllowDBNull,c.NumericPrecision,c.NumericScale
                    }).ToArray();
                    Assert.True(await reader.ReadAsync());
                    var cells = Enumerable.Range(0,reader.FieldCount).Select(i => Cell(reader,i)).ToArray();
                    events.Add(JsonSerializer.Serialize(new { columns,cells }));
                    Assert.False(await reader.ReadAsync());
                } while (await reader.NextResultAsync());
            }
            return events.ToArray();
        }
        if (ReferenceConnection() is not string cs) return;
        await using var reference = new SqlConnection(cs);
        await reference.OpenAsync();
        await VerifyReference(reference);
        var expected = await Read(reference);
        await using var local = new SqlConnection(fx.ConnectionString(encrypt:false,pooling:false));
        await local.OpenAsync();
        var actual = await Read(local);
        for (int i=0; i<Math.Min(expected.Length,actual.Length); i++)
            if (expected[i]!=actual[i]) log.WriteLine($"reference {expected[i]} local {actual[i]}");
        Assert.Equal(expected,actual);
    }
}
