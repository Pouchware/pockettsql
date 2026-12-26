//! The `sys.dm_*` functions that return rows. Each one is a query over its
//! arguments, `a.a1`, `a.a2` and so on, so it works alone and in `APPLY`.
use super::from::TvfColSpec;
use super::*;

struct Function {
    arguments: usize,
    columns: &'static [(&'static str, SqlType, bool)],
    /// The values of the columns, in order, and what follows them.
    query: &'static str,
}

const TEXT: SqlType = SqlType::NVarChar(None);
const NAME: SqlType = SqlType::NVarChar(Some(128));
const LONG_NAME: SqlType = SqlType::NVarChar(Some(4000));

fn find(name: &str) -> Option<Function> {
    let function = |arguments, columns, query| Some(Function { arguments, columns, query });
    match name {
        "DM_EXEC_SQL_TEXT" => function(1, &[
            ("dbid", SqlType::SmallInt, true), ("objectid", SqlType::Int, true), ("number", SqlType::SmallInt, true),
            ("encrypted", SqlType::Bit, false), ("text", TEXT, true),
        ], "SELECT CASE WHEN f.use ->> 0 IS NOT NULL THEN
                (SELECT d.database_id FROM __sys_databases_cache d WHERE d.name = tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1) END,
                f.use ->> 0, CASE WHEN f.use ->> 0 IS NOT NULL THEN 1 END, 0, COALESCE(m.definition, f.use ->> 1)
            FROM (SELECT tsql_sql_text(a1) AS use FROM a) f LEFT JOIN __sys_modules m ON m.object_id = f.use ->> 0
            WHERE f.use IS NOT NULL AND (f.use ->> 0 IS NULL OR m.object_id IS NOT NULL)"),
        // Plans have no form that a client of SQL Server could read.
        "DM_EXEC_QUERY_PLAN" => function(1, &[
            ("dbid", SqlType::SmallInt, true), ("objectid", SqlType::Int, true), ("number", SqlType::SmallInt, true),
            ("encrypted", SqlType::Bit, false), ("query_plan", SqlType::Xml, true),
        ], "SELECT NULL, NULL, NULL, 0, NULL FROM a WHERE 0 = 1"),
        "DM_EXEC_INPUT_BUFFER" => function(2, &[
            ("event_type", SqlType::NVarChar(Some(256)), true), ("parameters", SqlType::SmallInt, true), ("event_info", TEXT, true),
        ], "SELECT 'Language Event', 0, f.input FROM (SELECT tsql_input_buffer(a1) AS input FROM a) f WHERE f.input IS NOT NULL"),
        "DM_DB_STATS_PROPERTIES" => function(2, &[
            ("object_id", SqlType::Int, false), ("stats_id", SqlType::Int, false), ("last_updated", SqlType::DateTime2(7), true),
            ("rows", SqlType::BigInt, true), ("rows_sampled", SqlType::BigInt, true), ("steps", SqlType::Int, true),
            ("unfiltered_rows", SqlType::BigInt, true), ("modification_counter", SqlType::BigInt, true),
            ("persisted_sample_percent", SqlType::Float, true),
        ], "SELECT s.object_id, s.stats_id, t.updated_at, t.row_count, t.row_count, NULL, t.row_count, NULL,
                   CASE WHEN t.object_id IS NOT NULL THEN 0.0 END
            FROM a JOIN __view_sys_stats s ON s.object_id = a1 AND s.stats_id = a2
            LEFT JOIN __sys_table_stats t ON t.object_id = s.object_id"),
        "DM_DB_MISSING_INDEX_COLUMNS" => function(1, &[
            ("column_id", SqlType::Int, false), ("column_name", LONG_NAME, true), ("column_usage", LONG_NAME, true),
        ], "SELECT 0, NULL, NULL FROM a WHERE 0 = 1"),
        "DM_SQL_REFERENCING_ENTITIES" => function(2, &[
            ("referencing_schema_name", NAME, true), ("referencing_entity_name", NAME, true), ("referencing_id", SqlType::Int, false),
            ("referencing_class", SqlType::TinyInt, true), ("referencing_class_desc", SqlType::NVarChar(Some(60)), true),
            ("is_caller_dependent", SqlType::Bit, false),
        ], "SELECT s.name, o.name, d.referencing_id, 1, 'OBJECT_OR_COLUMN', MAX(d.is_caller_dependent)
            FROM (SELECT tsql_parsename(a1, 1) AS obj, tsql_parsename(a1, 2) AS sch, tsql_parsename(a1, 3) AS db,
                         CASE UPPER(a2) WHEN 'OBJECT' THEN 1 WHEN 'TYPE' THEN 6 END AS class FROM a) w
            JOIN __view_sys_sql_expression_dependencies d ON d.referenced_class = w.class
             AND d.referenced_entity_name = w.obj COLLATE SQL_Latin1_General_CP1_CI_AS
            JOIN __view_sys_objects o ON o.object_id = d.referencing_id
            JOIN __sys_schemas s ON s.schema_id = o.schema_id
            LEFT JOIN __view_sys_objects r ON r.object_id = d.referenced_id
            LEFT JOIN __sys_schemas rs ON rs.schema_id = r.schema_id
            WHERE w.sch IS NOT NULL AND w.db IS NULL
              AND CASE WHEN r.object_id IS NOT NULL THEN rs.name = w.sch COLLATE SQL_Latin1_General_CP1_CI_AS
                       WHEN d.is_caller_dependent THEN EXISTS (
                            SELECT 1 FROM __view_sys_objects e JOIN __sys_schemas es ON es.schema_id = e.schema_id
                            WHERE e.name = w.obj COLLATE SQL_Latin1_General_CP1_CI_AS AND es.name = w.sch COLLATE SQL_Latin1_General_CP1_CI_AS)
                       WHEN w.class = 6 THEN COALESCE(d.referenced_schema_name, 'dbo') = w.sch COLLATE SQL_Latin1_General_CP1_CI_AS
                       ELSE 0 END
            GROUP BY d.referencing_id"),
        _ => None,
    }
}

/// The query of a management function and its columns, or `None` for another name.
pub(super) fn lower(
    name: &str,
    args: &[Expr],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<Option<(String, Vec<TvfColSpec>)>, SqlError> {
    let Some(function) = find(name) else { return Ok(None) };
    let shown = name.to_ascii_lowercase();
    if args.len() < function.arguments {
        return Err(SqlError::new(313, 16, 3, format!(
            "An insufficient number of arguments were supplied for the procedure or function sys.{shown}.")));
    }
    if args.len() > function.arguments {
        return Err(SqlError::new(8144, 16, 3, format!("Procedure or function sys.{shown} has too many arguments specified.")));
    }
    // The answer belongs to the session and the catalog of this moment.
    ctx.has_volatile_sysvar = true;
    let query = match name {
        "DM_DB_STATS_PROPERTIES" => {
            let stats_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                ctx.conn,
                "__view_sys_stats",
                None,
            )?;
            function.query.replace("__view_sys_stats", &stats_src)
        }
        "DM_SQL_REFERENCING_ENTITIES" => {
            let deps_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                ctx.conn,
                "__view_sys_sql_expression_dependencies",
                None,
            )?;
            function
                .query
                .replace("__view_sys_sql_expression_dependencies", &deps_src)
        }
        _ => function.query.to_string(),
    };
    let mut values = Vec::with_capacity(args.len());
    for (i, arg) in args.iter().enumerate() {
        values.push(format!("({}) AS a{}", lower_expr(arg, ctx, outer_scope)?.sql, i + 1));
    }
    let names = function.columns.iter().map(|(name, ..)| *name).collect::<Vec<_>>().join(", ");
    let sql = format!(
        "WITH a AS MATERIALIZED (SELECT {}), found({names}) AS ({query}) SELECT * FROM found",
        values.join(", "),
    );
    let columns = function.columns.iter().map(|(name, ty, nullable)| ((*name).to_owned(), ty.clone(), *nullable)).collect();
    Ok(Some((sql, columns)))
}
