using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("0x")]
    [InlineData("0xDEADBEEF")]
    [InlineData("NULL")]
    [InlineData("123")]
    [InlineData("0x00")]
    [InlineData("0")]
    [InlineData("-1")]
    [InlineData("1.23")]
    [InlineData("intVar")]
    [InlineData("decVar")]
    [InlineData("moneyVar")]
    [InlineData("guidVar")]
    [InlineData("realVar")]
    [InlineData("floatVar")]
    [InlineData("strVar")]
    [InlineData("N'abc'")]
    [InlineData("0x0000")]
    [InlineData("0x0123456789ABCDEF")]
    [InlineData("smallVar")]
    [InlineData("bigVar")]
    [InlineData("bitVar")]
    [InlineData("tinyVar")]
    [InlineData("'text'")]
    [InlineData("variable")]
    [InlineData("nullVariable")]
    [InlineData("longVariable")]
    [InlineData("longLiteral")]
    [InlineData("fullLiteral")]
    [InlineData("dateVar")]
    [InlineData("timeVar")]
    [InlineData("datetimeVar")]
    [InlineData("datetime2Var")]
    [InlineData("offsetVar")]
    [InlineData("smallDateVar")]
    [InlineData("maxVar")]
    [InlineData("variantVar")]
    [InlineData("binaryVar")]
    [InlineData("smallMoneyVar")]
    public async Task ContextInfoAssignment(string input)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var bytes = string.Concat(Enumerable.Range(0,128).Select(i => i.ToString("X2")));
        var sql = input switch
        {
            "dateVar" => "DECLARE @v date='20240229'; SET CONTEXT_INFO @v",
            "timeVar" => "DECLARE @v time(3)='01:23:45.678'; SET CONTEXT_INFO @v",
            "datetimeVar" => "DECLARE @v datetime='2024-02-29T01:23:45.677'; SET CONTEXT_INFO @v",
            "datetime2Var" => "DECLARE @v datetime2(3)='2024-02-29T01:23:45.678'; SET CONTEXT_INFO @v",
            "offsetVar" => "DECLARE @v datetimeoffset(3)='2024-02-29T01:23:45.678+03:00'; SET CONTEXT_INFO @v",
            "smallDateVar" => "DECLARE @v smalldatetime='2024-02-29T01:23:45'; SET CONTEXT_INFO @v",
            "maxVar" => "DECLARE @v varbinary(max)=0xAB; SET CONTEXT_INFO @v",
            "variantVar" => "DECLARE @v sql_variant=7; SET CONTEXT_INFO @v",
            "binaryVar" => "DECLARE @v binary(4)=0xAA; SET CONTEXT_INFO @v",
            "smallMoneyVar" => "DECLARE @v smallmoney=-2; SET CONTEXT_INFO @v",
            "decVar" => "DECLARE @v decimal(18,3)=-12345.6; SET CONTEXT_INFO @v",
            "moneyVar" => "DECLARE @v money=2; SET CONTEXT_INFO @v",
            "guidVar" => "DECLARE @v uniqueidentifier='12345678-1234-5678-ABCD-123456789012'; SET CONTEXT_INFO @v",
            "realVar" => "DECLARE @v real=0.5; SET CONTEXT_INFO @v",
            "floatVar" => "DECLARE @v float=0.5; SET CONTEXT_INFO @v",
            "strVar" => "DECLARE @v varchar(10)='abc'; SET CONTEXT_INFO @v",
            "intVar" => "DECLARE @v int=7; SET CONTEXT_INFO @v",
            "smallVar" => "DECLARE @v smallint=7; SET CONTEXT_INFO @v",
            "bigVar" => "DECLARE @v bigint=7; SET CONTEXT_INFO @v",
            "tinyVar" => "DECLARE @v tinyint=7; SET CONTEXT_INFO @v",
            "bitVar" => "DECLARE @v bit=1; SET CONTEXT_INFO @v",
            "variable" => "DECLARE @v varbinary(8)=0x010203; SET CONTEXT_INFO @v",
            "nullVariable" => "DECLARE @v varbinary(8); SET CONTEXT_INFO @v",
            "longVariable" => $"DECLARE @v varbinary(129)=0x{bytes}88; SET CONTEXT_INFO @v",
            "longLiteral" => $"SET CONTEXT_INFO 0x{bytes}88",
            "fullLiteral" => $"SET CONTEXT_INFO 0x{bytes}",
            _ => $"SET CONTEXT_INFO {input}"
        };
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, "SET CONTEXT_INFO 0x55");
            try { events.Add(await Execute(client, sql)); }
            catch (SqlException e)
            {
                foreach (SqlError error in e.Errors)
                    events.Add((error.Number, error.Class, error.State, error.Message));
            }
            await using var check = new SqlCommand("SELECT CONTEXT_INFO(), DATALENGTH(CONTEXT_INFO())", client);
            await using var rows = await check.ExecuteReaderAsync();
            Assert.True(await rows.ReadAsync());
            events.Add((rows.GetDataTypeName(0), rows.GetValue(1), rows.IsDBNull(0) ? null :
                Convert.ToHexString(rows.GetFieldValue<byte[]>(0))));
            log.WriteLine(string.Join(Environment.NewLine, events));
            return events;
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false,pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
