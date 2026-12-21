using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData(false,"ANSI_NULLS")]
    [InlineData(true,"ANSI_NULLS")]
    [InlineData(false,"QUOTED_IDENTIFIER")]
    [InlineData(true,"QUOTED_IDENTIFIER")]
    [InlineData(false,"ARITHABORT")]
    [InlineData(true,"ARITHABORT")]
    [InlineData(false,"DATEFIRST")]
    [InlineData(true,"DATEFIRST")]
    public async Task PreparedContext(bool mars, string option)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(new SqlConnectionStringBuilder(connectionString)
                { MultipleActiveResultSets = mars, Pooling = false }.ConnectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            string Set(bool initial) => $"SET {option} " + (option == "DATEFIRST" ? (initial ? "1" : "3") : (initial ? "ON" : "OFF"));
            await Execute(client, Set(true));
            await using var cmd = new SqlCommand("SELECT @v+1", client);
            var parameter = cmd.Parameters.Add("@v", System.Data.SqlDbType.Int);
            cmd.Prepare();
            for (int i=0; i<3; i++)
            {
                if (i > 0) await Execute(client, Set(i == 2));
                parameter.Value = i;
                try { events.Add((int)(await cmd.ExecuteScalarAsync())!); }
                catch (SqlException ex)
                {
                    foreach (SqlError error in ex.Errors)
                        events.Add((error.Number, error.Class, error.State, error.Message));
                }
            }
            log.WriteLine(string.Join(Environment.NewLine, events));
            return events;
        }
        var expected = await Run(cs, true);
        var actual = await Run(fx.ConnectionString(encrypt:false,pooling:false), false);
        Assert.Equal(expected, actual);
    }
}
