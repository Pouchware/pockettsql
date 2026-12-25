//! The functions of change data capture. They read the tables of the cdc schema.
use super::*;
use crate::binder::from::inline_arguments;
use crate::subst::subst_expr;
use pockettsql_parser::{FunctionArg, ObjectName, Stmt, parse_batch, parser::parse_parameter_list};

const TIMES: &str = "lsn_time_mapping";
const INSTANCES: &str = "change_tables";
const START: &str = "(SELECT i.start_lsn FROM cdc.change_tables i WHERE i.capture_instance = @instance)";
const LAST: &str = "(SELECT MAX(m.start_lsn) FROM cdc.lsn_time_mapping m)";
const ORDINAL: &str = "(SELECT c.column_ordinal FROM cdc.captured_columns c JOIN cdc.change_tables i ON i.object_id = c.object_id
    WHERE i.capture_instance = @instance AND c.column_name = @column)";

struct Definition {
    params: &'static str,
    /// The table whose name an error gives in a database without change data capture.
    reads: Option<&'static str>,
    result: SqlType,
    /// The values, in T-SQL, that go into the SQL in place of $1, $2, …
    values: Vec<String>,
    sql: &'static str,
}

fn definition(name: &str) -> Option<Definition> {
    let lsn = SqlType::Binary(10);
    let define = |params, reads, result, values: &[&str], sql| Some(Definition {
        params, reads, result, values: values.iter().map(|&value| value.to_owned()).collect(), sql,
    });
    const LSN: &str = "@lsn binary(10)";
    const COLUMN: &str = "@instance sysname, @column sysname";
    match name {
        "FN_CDC_GET_MAX_LSN" => define("", Some(TIMES), lsn, &[LAST], "$1"),
        "FN_CDC_GET_MIN_LSN" => define("@instance sysname", Some(INSTANCES), lsn, &[START], "COALESCE($1, X'00000000000000000000')"),
        "FN_CDC_INCREMENT_LSN" => define(LSN, None, lsn, &["@lsn"], "tsql_cdc_lsn_step($1, 1)"),
        "FN_CDC_DECREMENT_LSN" => define(LSN, None, lsn, &["@lsn"], "tsql_cdc_lsn_step($1, -1)"),
        "FN_CDC_MAP_LSN_TO_TIME" => define(LSN, Some(TIMES), SqlType::DateTime,
            &["(SELECT m.tran_end_time FROM cdc.lsn_time_mapping m WHERE m.start_lsn = @lsn)"], "$1"),
        "FN_CDC_MAP_TIME_TO_LSN" => define("@operator nvarchar(30), @time datetime", Some(TIMES), lsn, &["CASE LOWER(@operator)
            WHEN 'largest less than' THEN (SELECT MAX(m.start_lsn) FROM cdc.lsn_time_mapping m WHERE m.tran_end_time < @time)
            WHEN 'largest less than or equal' THEN (SELECT MAX(m.start_lsn) FROM cdc.lsn_time_mapping m WHERE m.tran_end_time <= @time)
            WHEN 'smallest greater than' THEN (SELECT MIN(m.start_lsn) FROM cdc.lsn_time_mapping m WHERE m.tran_end_time > @time)
            WHEN 'smallest greater than or equal' THEN (SELECT MIN(m.start_lsn) FROM cdc.lsn_time_mapping m WHERE m.tran_end_time >= @time) END"], "$1"),
        "FN_CDC_GET_COLUMN_ORDINAL" => define(COLUMN, Some(INSTANCES), SqlType::Int, &[ORDINAL], "$1"),
        "FN_CDC_IS_BIT_SET" => define("@position int, @mask varbinary(128)", None, SqlType::Bit, &["@position", "@mask"], "tsql_cdc_bit($1, $2)"),
        "FN_CDC_HAS_COLUMN_CHANGED" => define("@instance sysname, @column sysname, @mask varbinary(128)", Some(INSTANCES), SqlType::Bit,
            &[ORDINAL, "@mask", ORDINAL], "CASE WHEN $1 IS NOT NULL AND $2 IS NOT NULL THEN tsql_cdc_bit($3, $2) END"),
        // The query functions of the capture instances call this one.
        "FN_CDC_CHECK_PARAMETERS" => define(
            "@instance sysname, @from binary(10), @to binary(10), @option nvarchar(30), @net bit", Some(INSTANCES), SqlType::Bit,
            &["@from", "@to", START, LAST, "@option", "@net"], "tsql_cdc_check($1, $2, $3, $4, $5, $6)"),
        _ => None,
    }
}

fn expression(text: &str) -> Result<Expr, SqlError> {
    match parse_batch(&format!("PRINT {text}"))?.statements.first() {
        Some(Stmt::Print(value)) => Ok(value.clone()),
        _ => Err(SqlError::internal("Expected an expression.")),
    }
}

pub(super) fn lower(
    name: &ObjectName, args: &[FunctionArg], ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<Option<BoundExpr>, SqlError> {
    let Some(found) = definition(&name.table_name().to_ascii_uppercase()) else { return Ok(None) };
    if !name.schema_name().is_some_and(|schema| schema.eq_ignore_ascii_case("sys")) {
        return Ok(None);
    }
    let args = args.iter().map(|arg| match arg {
        FunctionArg::Expr(value) => Ok(value.clone()),
        FunctionArg::Star => Err(SqlError::invalid_syntax("*")),
    }).collect::<Result<Vec<_>, _>>()?;
    let params = if found.params.is_empty() { Vec::new() } else { parse_parameter_list(found.params)? };
    let map = inline_arguments(name, &params, &args, ctx, scope)?;
    if let Some(table) = found.reads && ctx.find_table_cached("cdc", table)?.is_none() {
        // The server finds this out when it runs the function.
        return Ok(Some(BoundExpr {
            sql: format!("tsql_raise_err(208, 'Invalid object name ''cdc.{table}''.')"), sql_type: found.result, nullable: true,
        }));
    }
    let mut sql = String::new();
    let mut values = Vec::new();
    for value in &found.values {
        values.push(lower_expr(&subst_expr(&expression(value)?, &map), ctx, scope)?.sql);
    }
    let mut parts = found.sql.split('$');
    sql.push_str(parts.next().unwrap_or_default());
    for part in parts {
        let (number, rest) = part.split_at(1);
        let value = number.parse::<usize>().ok().and_then(|n| values.get(n - 1)).ok_or_else(|| SqlError::internal("Missing value."))?;
        sql.push_str(&format!("({value}){rest}"));
    }
    Ok(Some(BoundExpr { sql, sql_type: found.result, nullable: true }))
}
