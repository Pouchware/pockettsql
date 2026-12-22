using System.Data;
using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    /// A parameter without a value asks for the default of the procedure.
    [Fact]
    public async Task DefaultArguments()
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var name = $"dbo.Default{Guid.NewGuid():N}";
        async Task<List<object>> Run(string connectionString, bool reference)
        {
            var events = new List<object>();
            await using var client = new SqlConnection(connectionString);
            await client.OpenAsync();
            if (reference) await VerifyReference(client);
            await Execute(client, $"CREATE PROCEDURE {name} @a int = 5, @b varchar(10) = 'dd', @c int, @o int = 7 OUTPUT AS BEGIN SELECT @a, @b, @c, @o; SET @o = ISNULL(@o, 0) + 1 END");
            try
            {
                foreach (var (label, a, b, c, output) in new (string, object?, object?, object?, bool)[]
                {
                    ("given", 1, "x", 2, false), ("default", null, null, 2, false), ("null", DBNull.Value, DBNull.Value, 2, false),
                    ("required", 1, "x", null, false), ("output", null, "x", 2, true), ("default", null, null, 2, false)
                })
                {
                    await using var cmd = new SqlCommand(name, client) { CommandType = CommandType.StoredProcedure };
                    cmd.Parameters.Add("@a", SqlDbType.Int).Value = a;
                    cmd.Parameters.Add("@b", SqlDbType.VarChar, 10).Value = b;
                    cmd.Parameters.Add("@c", SqlDbType.Int).Value = c;
                    var o = cmd.Parameters.Add("@o", SqlDbType.Int);
                    if (output) o.Direction = ParameterDirection.InputOutput;
                    await Record(label, cmd, events);
                    events.Add(o.Value ?? "unset");
                }
                foreach (var value in new object?[] { 3, null, DBNull.Value, 3, null })
                {
                    await using var cmd = new SqlCommand("SELECT @v", client);
                    cmd.Parameters.Add("@v", SqlDbType.Int).Value = value;
                    await Record("text", cmd, events);
                }
            }
            finally
            {
                await Execute(client, $"DROP PROCEDURE {name}");
            }
            log.WriteLine($"{reference} {string.Join(", ", events)}");
            return events;
        }
        async Task Record(string label, SqlCommand cmd, List<object> events)
        {
            events.Add(label);
            try
            {
                await using var reader = await cmd.ExecuteReaderAsync();
                while (await reader.ReadAsync())
                    for (var i = 0; i < reader.FieldCount; i++) events.Add(reader.IsDBNull(i) ? "NULL" : reader.GetValue(i));
            }
            catch (SqlException ex)
            {
                events.Add((ex.Number, ex.Class, ex.State, ex.Message));
            }
        }
        Assert.Equal(await Run(cs, true), await Run(fx.ConnectionString(encrypt: false, pooling: false), false));
    }
}
