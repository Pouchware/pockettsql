using Microsoft.Data.SqlClient;
using Xunit;

namespace DotnetCompat;

public sealed partial class TypedOracleTests
{
    [Theory]
    [InlineData("id int NOT NULL, v int", "")]
    [InlineData("id int PRIMARY KEY NONCLUSTERED, v int", "")]
    [InlineData("id int PRIMARY KEY NONCLUSTERED, v int", "CREATE CLUSTERED INDEX cx ON {0}(v DESC)")]
    [InlineData("id int NOT NULL, v int, PRIMARY KEY NONCLUSTERED(id DESC), UNIQUE CLUSTERED(v ASC)", "")]
    [InlineData("id int PRIMARY KEY, v int", "ALTER TABLE {0} ADD UNIQUE NONCLUSTERED(v DESC)")]
    [InlineData("id int NOT NULL, v int, PRIMARY KEY(id DESC)", "CREATE UNIQUE INDEX ux ON {0}(v, id DESC)")]
    [InlineData("id int NOT NULL, v int", "CREATE INDEX a ON {0}(id); CREATE INDEX b ON {0}(v); DROP INDEX a ON {0}; CREATE INDEX c ON {0}(id DESC)")]
    [InlineData("id int UNIQUE, v int PRIMARY KEY NONCLUSTERED", "")]
    [InlineData("id int UNIQUE CLUSTERED, v int PRIMARY KEY", "")]
    [InlineData("id int NOT NULL, v int", "CREATE UNIQUE INDEX a ON {0}(id); CREATE CLUSTERED INDEX b ON {0}(v DESC); DROP INDEX b ON {0}")]
    public async Task IndexLayout(string columns, string after)
    {
        var cs = ReferenceConnection();
        if (cs == null) return;
        var table = $"dbo.Layout{Guid.NewGuid():N}";
        async Task<List<object[]>> Run(string connectionString, bool reference)
        {
            await using var conn = new SqlConnection(connectionString);
            await conn.OpenAsync();
            if (reference) await VerifyReference(conn);
            await Execute(conn, $"CREATE TABLE {table}({columns})");
            try
            {
                if (after.Length > 0) await Execute(conn, string.Format(after, table));
                await using var cmd = new SqlCommand($"""
                    SELECT i.index_id,i.type,i.type_desc,i.is_primary_key,i.is_unique,i.is_unique_constraint,
                           c.column_id,c.key_ordinal,c.is_descending_key
                    FROM sys.indexes i LEFT JOIN sys.index_columns c
                      ON i.object_id=c.object_id AND i.index_id=c.index_id
                    WHERE i.object_id=OBJECT_ID('{table}')
                    ORDER BY i.index_id,c.key_ordinal
                    """, conn);
                var result = new List<object[]>();
                await using var rows = await cmd.ExecuteReaderAsync();
                while (await rows.ReadAsync())
                {
                    var values = new object[rows.FieldCount];
                    rows.GetValues(values);
                    result.Add(values);
                    log.WriteLine(string.Join(", ", values.Select(v => $"{v.GetType().Name}({v})")));
                }
                return result;
            }
            finally { await Execute(conn, $"DROP TABLE {table}"); }
        }
        var expected = await Run(cs, true);
        Assert.NotEmpty(expected);
        Assert.Equal(expected, await Run(fx.ConnectionString(encrypt:false,pooling:false), false));
    }
}
