use pockettsql_types::type_pair::{self, Operation};
use pockettsql_types::collation::Name;
use crate::binder::Clause;
use pockettsql_parser::{OrderByExpr, WindowSpec};
use super::argument_types;
use super::*;

// NULLIF exposes the first literal's narrow integer type. Compare in
// the ordinary promoted domain first, including mixed text and numbers.
/// Reports a damaged JSON text or path of a constant when the statement is compiled.
fn check_folded(bound: &BoundExpr, ctx: &BindContext<'_>) -> Result<(), SqlError> {
    let values = ctx.params.iter().map(crate::lower::sql_value_to_sqlite_param);
    let read = ctx.conn.prepare_cached(&format!("SELECT {}", bound.sql)).and_then(|mut statement| {
        let used = statement.parameter_count();
        statement.query(rusqlite::params_from_iter(values.take(used)))?.next().map(|_| ())
    });
    match read.err().and_then(|error| SqlError::from_storage_function(&error.to_string())) {
        Some(error) if matches!(error.number, 13607..=13609 | 13623..=13625) => Err(error),
        _ => Ok(()),
    }
}

fn integer_constant(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Int(n) => n.parse().ok(),
        Expr::Unary { op: UnaryOp::Minus, expr } => integer_constant(expr)?.checked_neg(),
        Expr::Unary { op: UnaryOp::Plus, expr } => integer_constant(expr),
        _ => None,
    }
}

// A proof for metadata only. Do not rewrite the expression or move failures
// out of their original evaluation scope. Only use INT intermediates here.
pub(crate) fn known_int(expr: &Expr) -> Option<i32> {
    match expr {
        Expr::BinaryOp { op, left, right } => {
            let a = known_int(left)?;
            let b = known_int(right)?;
            match op {
                BinaryOp::Add => a.checked_add(b),
                BinaryOp::Sub => a.checked_sub(b),
                BinaryOp::Mul => a.checked_mul(b),
                BinaryOp::Div => a.checked_div(b),
                BinaryOp::Mod => a.checked_rem(b),
                _ => None,
            }
        }
        Expr::Cast { expr, sql_type: SqlType::Int, .. } => known_int(expr),
        _ => i32::try_from(integer_constant(expr)?).ok(),
    }
}

// SQL Server describes ISNULL after converting the fallback. Conversion
// failures affect metadata, but may only raise if that branch is selected.
fn replacement_nullable(arg: &FunctionArg, source: &SqlType, target: &SqlType, nullable: bool) -> bool {
    let FunctionArg::Expr(expr) = arg else { return nullable; };
    if *target == SqlType::Xml && matches!(expr, Expr::String { .. }) { return true; }
    if source.is_datetime() && source != target
        || matches!(target, SqlType::VarChar(None) | SqlType::NVarChar(None)) && !source.is_string() && *source != SqlType::Null
        || target.is_decimal() && super::is_binary_value(source)
    {
        return true;
    }
    if let Expr::String { value, .. } = expr && *target == SqlType::UniqueIdentifier {
        return pockettsql_types::parse_guid_str(value).is_err();
    }
    if let Expr::String { value, .. } = expr && target.is_datetime() {
        return !value.trim().is_empty() && pockettsql_catalog::functions::parse_datetime_any(value).is_none();
    }
    if !target.is_numeric() { return nullable; }
    let value = match expr {
        Expr::String { value, .. } => SqlValue::String(value.clone()),
        Expr::Float(n) | Expr::Int(n) => match SqlValue::numeric_literal(n) {
            Ok((_, v)) => v,
            Err(_) => return true,
        },
        _ => match known_int(expr) {
            Some(n) => SqlValue::Int(n),
            None => return nullable,
        },
    };
    value.coerce_numeric(target).is_err()
}

/// How a function reads the bytes of text: 1 for UTF-16, or a code page.
fn text_form(arg: Option<&FunctionArg>, ty: &SqlType, ctx: &BindContext<'_>) -> u16 {
    match arg {
        Some(FunctionArg::Expr(expr)) if ty.is_ansi() => helpers::code_page(expr, ctx),
        _ => 1,
    }
}

/// The order that a search has when one of its arguments is national text.
fn search_collation(name: &str, types: &[SqlType]) -> String {
    let ty = types.iter().find(|ty| super::is_unicode(ty)).unwrap_or(&SqlType::VarChar(None));
    pockettsql_types::collation::comparison_name(name, ty).to_string()
}

fn nullif_metadata(args: &[FunctionArg], ty: &SqlType, coll: &str) -> (SqlType, bool) {
    let [FunctionArg::Expr(first), FunctionArg::Expr(second)] = args else {
        return (ty.clone(), true);
    };
    let result = if *ty == SqlType::Int && let Some(n) = integer_constant(first) {
        if SqlType::TinyInt.accepts_integer_storage(n) { SqlType::TinyInt }
        else if SqlType::SmallInt.accepts_integer_storage(n) { SqlType::SmallInt }
        else { SqlType::Int }
    } else { ty.clone() };
    let nullable = match (first, second) {
        (Expr::String { value: a, .. }, Expr::String { value: b, .. }) => {
            pockettsql_types::Collation::from_name(coll).is_none_or(|c| c.key(a) == c.key(b))
        }
        (Expr::String { .. }, Expr::Null) => false,
        (_, Expr::Null) if integer_constant(first).is_some() => false,
        _ => {
            // Only fold exact integer constants. A failed conversion must
            // still be evaluated in the statement's runtime error scope.
            let number = |expr: &Expr| match expr {
                Expr::String { value, .. } => match SqlValue::String(value.clone()).coerce_numeric(&SqlType::Int) {
                    Ok(SqlValue::Int(n)) => Some(i64::from(n)),
                    _ => None,
                },
                _ => known_int(expr).map(i64::from),
            };
            // An explicit cast or arithmetic on the first operand keeps
            // its declared metadata even if the value is constant.
            if !matches!(first, Expr::String { .. }) && integer_constant(first).is_none() {
                return (result, true);
            }
            number(first).zip(number(second)).is_none_or(|(a, b)| a == b)
        }
    };
    (result, nullable)
}

/// A position in text of the type max.
fn large_position(sql: &str, ty: &SqlType) -> String {
    if ty.is_integer() || *ty == SqlType::Null { sql.to_owned() }
    else { format!("tsql_convert('BIGINT', {sql}, 0, 0{})", conversion_source(ty, &SqlType::BigInt)) }
}

fn string_position(sql: &str, ty: &SqlType) -> String {
    if matches!(ty, SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::Null) { sql.to_owned() }
    else { format!("tsql_convert('INT', {sql}, 0, 0{})", conversion_source(ty, &SqlType::Int)) }
}

/// `{fn CONCAT(a, b)}`: the plus operator, but only for text and binary values.
fn odbc_concat(left: &Expr, right: &Expr, ctx: &mut BindContext<'_>, scope: &[ScopeColumn]) -> Result<BoundExpr, SqlError> {
    let joins = |ty: &SqlType| ty.is_string() || matches!(ty, SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::Null);
    let (l, r) = (lower_expr(left, ctx, scope)?.sql_type, lower_expr(right, ctx, scope)?.sql_type);
    if !joins(&l) || !joins(&r) {
        return Err(if l == r {
            invalid_operand(&l, "concat")
        } else {
            SqlError::new(402, 16, 1, format!("The data types {} and {} are incompatible in the concat operator.",
                type_pair::shown(&l), type_pair::shown(&r)))
        });
    }
    let sum = Expr::BinaryOp { op: BinaryOp::Add, left: Box::new(left.clone()), right: Box::new(right.clone()) };
    lower_expr(&sum, ctx, scope)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn lower_function_call(
    name: &ObjectName,
    distinct: bool,
    args: &[FunctionArg],
    within_group: Option<&[pockettsql_parser::OrderByExpr]>,
    over: Option<&pockettsql_parser::WindowSpec>,
    ignore_nulls: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    if let ([part], [FunctionArg::Expr(left), FunctionArg::Expr(right)]) = (&name.parts[..], args) && part == ODBC_CONCAT {
        return odbc_concat(left, right, ctx, scope);
    }
    if let Some((value, alone)) = crate::subst::parameter_value(name, args) {
        let mut bound = lower_expr(value, ctx, scope)?;
        // SQLite gives an aggregate to the query whose columns it names.
        if alone && !value.columns().is_empty() && let Some(own) = helpers::own_columns(scope, ctx).first() {
            bound.sql = format!("CASE WHEN 1 THEN {} ELSE {} END", bound.sql, own.sql_ref());
        }
        return Ok(bound);
    }
    let fn_upper = name.table_name().to_ascii_uppercase();
    if name.parts.len() == 1 {
        super::arity::check(&fn_upper, args.len(), ctx.vars.compat_level())?;
    }

    let row_aggregate = matches!(fn_upper.as_str(), "SUM" | "AVG" | "MIN" | "MAX" | "COUNT" | "COUNT_BIG"
            | "STRING_AGG" | "CHECKSUM_AGG" | "STDEV" | "STDEVP"
            | "VAR" | "VARP" | "APPROX_COUNT_DISTINCT" | "APPROX_PERCENTILE_CONT" | "APPROX_PERCENTILE_DISC"
            | "JSON_ARRAYAGG" | "JSON_OBJECTAGG");
    if ctx.output_object.is_some() {
        if over.is_some() {
            return Err(SqlError::new(4108, 15, 1, "Windowed functions can only appear in the SELECT or ORDER BY clauses."));
        }
        if row_aggregate || matches!(fn_upper.as_str(), "GROUPING" | "GROUPING_ID") {
            return Err(SqlError::new(158, 15, 1, "An aggregate may not appear in the OUTPUT clause."));
        }
    }

    if matches!(fn_upper.as_str(), "GROUPING" | "GROUPING_ID") {
        let single = fn_upper == "GROUPING";
        if args.len() > 32 || (single && args.len() != 1) {
            return Err(SqlError::new(174, 15, 1, format!("Invalid argument count for {fn_upper}.")));
        }
        let grouping = ctx.grouping.as_ref().ok_or_else(|| SqlError::new(
            8160, 15, 1, "A GROUPING or GROUPING_ID function can only be specified when there is a GROUP BY clause."
        ))?;
        let mut mask = 0i32;
        for (index, arg) in args.iter().enumerate() {
            let omitted = match arg {
                FunctionArg::Expr(expr) => grouping.omitted(expr),
                FunctionArg::Star => None,
            }.ok_or_else(|| SqlError::new(8161, 15, 1, format!(
                "Argument {} of the {fn_upper} function does not match any of the expressions in the GROUP BY clause.", index + 1
            )))?;
            mask = (mask << 1) | i32::from(omitted);
        }
        return Ok(BoundExpr {
            sql: mask.to_string(),
            sql_type: if single { SqlType::TinyInt } else { SqlType::Int },
            nullable: false,
        });
    }

    if over.is_some() {
        match ctx.clause {
            Clause::Select => {}
            Clause::Aggregate | Clause::Window => return Err(SqlError::new(4109, 15, 1,
                "Windowed functions cannot be used in the context of another windowed function or aggregate.")),
            _ => return Err(SqlError::new(4108, 15, 1, "Windowed functions can only appear in the SELECT or ORDER BY clauses.")),
        }
    } else if row_aggregate && let Some(error) = misplaced_aggregate(ctx) {
        return Err(error);
    }
    if row_aggregate && over.is_none() && !ctx.outer_widths.is_empty() {
        // The separator of STRING_AGG has its own check.
        check_outer_aggregate(if fn_upper == "STRING_AGG" { &args[..1] } else { args }, ctx, scope)?;
    }

    if name.parts.len() == 1 && let Some(state) = window_function_state(&fn_upper) && over.is_none() {
        return Err(SqlError::new(10753, 15, state, format!("The function '{fn_upper}' must have an OVER clause.")));
    }

    // Aggregate arguments are evaluated before the grouping projection.
    let saved = (row_aggregate && over.is_none())
        .then(|| (ctx.grouping.take(), std::mem::take(&mut ctx.ungrouped)));
    let grouped = over.is_some() || distinct || !matches!(&saved, Some((None, _)));
    let outer = ctx.clause;
    if over.is_some() {
        ctx.clause = Clause::Window;
    } else if row_aggregate {
        ctx.clause = Clause::Aggregate;
    }
    // The server does not compute a constant that it only has to count. The
    // result of a conversion can be NULL, so it makes that one for a row.
    let counts_rows = ctx.one_total && over.is_none() && !distinct && matches!(fn_upper.as_str(), "COUNT" | "COUNT_BIG")
        && matches!(args, [FunctionArg::Expr(e)] if crate::binder::startup::never_null(e, scope.is_empty()))
        && !pockettsql_types::arithmetic_returns_null(ctx.vars.ansi_warnings(), ctx.vars.arithabort());
    let first = ctx.params.len();
    let mut result = lower_call_body(name, distinct, args, within_group, over, ignore_nulls, ctx, scope, fn_upper, grouped);
    if counts_rows && let Ok(count) = &mut result {
        ctx.drop_params(first);
        count.sql = "COUNT(*)".into();
    }
    ctx.clause = outer;
    if let Some((group, ungrouped)) = saved {
        ctx.grouping = group;
        ctx.ungrouped = ungrouped;
    }
    result
}

/// The aggregates that report message 8153.
fn notes_null(function: &str) -> bool {
    matches!(function, "SUM" | "AVG" | "MIN" | "MAX" | "COUNT" | "COUNT_BIG" | "APPROX_COUNT_DISTINCT" | "CHECKSUM_AGG"
        | "STDEV" | "STDEVP" | "VAR" | "VARP")
}

/// MIN and MAX of the whole table read one end of an index on the column, and
/// so they never meet a NULL. Any other form of the argument would read all rows.
fn leads_index(expr: &Expr, ctx: &BindContext<'_>) -> bool {
    let (Some(name), [(_, table)]) = (match expr {
        Expr::Ident(name) | Expr::QuotedIdent(name) => Some(name),
        Expr::CompoundIdent(parts) => parts.last(),
        _ => None,
    }, ctx.table_aliases.as_slice()) else {
        return false;
    };
    ctx.conn.prepare_cached("SELECT 1 FROM pragma_index_list(?1) l, pragma_index_info(l.name) i \
        WHERE l.partial = 0 AND i.seqno = 0 AND i.name = ?2 COLLATE NOCASE")
        .and_then(|mut found| found.exists([table.physical_name.as_str(), name.as_str()]))
        .unwrap_or(false)
}

/// The error state of a function that only exists with OVER.
fn window_function_state(name: &str) -> Option<u8> {
    match name {
        "LAG" | "LEAD" | "FIRST_VALUE" | "LAST_VALUE" => Some(1),
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "NTILE" | "CUME_DIST" | "PERCENT_RANK"
        | "PERCENTILE_CONT" | "PERCENTILE_DISC" => Some(3),
        _ => None,
    }
}

pub(crate) fn group_by_expression_error() -> SqlError {
    SqlError::new(144, 15, 1,
        "Cannot use an aggregate or a subquery in an expression used for the group by list of a GROUP BY clause.")
}

pub(crate) fn nested_aggregate_error() -> SqlError {
    SqlError::new(130, 15, 1,
        "Cannot perform an aggregate function on an expression containing an aggregate or a subquery.")
}

/// An aggregate belongs to the query whose columns it names.
fn check_outer_aggregate(args: &[FunctionArg], ctx: &BindContext<'_>, scope: &[ScopeColumn]) -> Result<(), SqlError> {
    let mut owner = None;
    for column in plain_arguments(args).flat_map(crate::binder::written_columns) {
        let parts: Vec<&str> = column.iter().map(String::as_str).collect();
        // Another check reports a name that does not exist.
        let Some(level) = helpers::level_of_column(&parts, scope, ctx) else { return Ok(()) };
        if *owner.get_or_insert(level) != level {
            return Err(SqlError::new(8124, 16, 1, "Multiple columns are specified in an aggregated expression containing an outer reference. If an expression being aggregated contains an outer reference, then that outer reference must be the only column referenced in the expression."));
        }
    }
    let Some(level) = owner.filter(|level| *level > 0) else { return Ok(()) };
    let crossed = &ctx.outer_clauses[ctx.outer_clauses.len().saturating_sub(level)..];
    if crossed.contains(&None) {
        return Err(SqlError::new(4101, 15, 1, "Aggregates on the right side of an APPLY cannot reference columns from the left side."));
    }
    crossed.first().copied().flatten().and_then(misplaced_in).map_or(Ok(()), Err)
}

/// The separator is a literal, what the server computes from literals, or a variable.
fn is_separator(e: &Expr) -> bool {
    fn literal(e: &Expr) -> bool {
        match e {
            Expr::Cast { .. } | Expr::Convert { .. } | Expr::Var(_) => false,
            Expr::BinaryOp { left, right, .. } => literal(left) && literal(right),
            Expr::Collate { expr, .. } => literal(expr),
            Expr::FunctionCall { args, .. } => plain_arguments(args).all(literal),
            _ => e.columns().is_empty(),
        }
    }
    matches!(e, Expr::Var(_)) || literal(e)
        || matches!(e, Expr::FunctionCall { name, args, .. } if crate::subst::parameter_value(name, args).is_some())
}

fn misplaced_aggregate(ctx: &BindContext<'_>) -> Option<SqlError> {
    if ctx.clause == Clause::Where && ctx.in_projection { return None }
    misplaced_in(ctx.clause)
}

fn misplaced_in(clause: Clause) -> Option<SqlError> {
    let (number, message) = match clause {
        Clause::Select | Clause::Having | Clause::Window => return None,
        Clause::Where => (147, "An aggregate may not appear in the WHERE clause unless it is in a subquery contained in a HAVING clause or a select list, and the column being aggregated is an outer reference."),
        Clause::On => (1015, "An aggregate cannot appear in an ON clause unless it is in a subquery contained in a HAVING clause or select list, and the column being aggregated is an outer reference."),
        Clause::GroupBy => return Some(group_by_expression_error()),
        Clause::Set => (157, "An aggregate may not appear in the set list of an UPDATE statement."),
        Clause::Values => (5310, "Aggregates are not allowed in the VALUES list of an INSERT statement."),
        Clause::Aggregate => return Some(nested_aggregate_error()),
        Clause::Top => (162, "Invalid expression in a TOP or OFFSET clause."),
    };
    Some(SqlError::new(number, 15, 1, message))
}

#[allow(clippy::too_many_arguments)]
fn lower_call_body(
    name: &ObjectName,
    distinct: bool,
    args: &[FunctionArg],
    within_group: Option<&[OrderByExpr]>,
    over: Option<&WindowSpec>,
    ignore_nulls: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
    fn_upper: String,
    grouped: bool,
) -> Result<BoundExpr, SqlError> {
    // SELECT INTO numbers the rows after the query.
    if fn_upper == "IDENTITY" && let [FunctionArg::Expr(Expr::Cast { sql_type, .. }), _, _] = args {
        return Ok(BoundExpr { sql: "NULL".into(), sql_type: sql_type.clone(), nullable: false });
    }
    if fn_upper.starts_with("FN_CDC_") && let Some(bound) = super::change_capture::lower(name, args, ctx, scope)? {
        return Ok(bound);
    }
    if fn_upper == "ISJSON" && !args.is_empty() {
        let e0 = match &args[0] {
            FunctionArg::Expr(e) => lower_expr(e, ctx, scope)?,
            FunctionArg::Star => return Err(SqlError::invalid_syntax("Invalid ISJSON argument.")),
        };
        argument_types::check(&fn_upper, 0, args.len(), &e0.sql_type)?;
        let sql = if args.len() >= 2 {
            match &args[1] {
                FunctionArg::Expr(Expr::Ident(kind)) if !["VALUE", "SCALAR", "ARRAY", "OBJECT"].iter().any(|known| kind.eq_ignore_ascii_case(known)) =>
                    return Err(SqlError::new(155, 15, 1, format!("'{kind}' is not a recognized isjson option."))),
                FunctionArg::Expr(Expr::Ident(kind_id)) => {
                    let k_idx = ctx.push_param(SqlValue::String(kind_id.to_ascii_uppercase()));
                    format!("tsql_isjson({}, ?{k_idx})", e0.sql)
                }
                _ => return Err(SqlError::new(1023, 15, 1, "Invalid parameter 2 specified for isjson.")),
            }
        } else {
            format!("tsql_isjson({})", e0.sql)
        };
        return Ok(BoundExpr {
            sql,
            sql_type: SqlType::Int,
            nullable: true,
        });
    }

    // Special datepart first-arg handling for DATEADD / DATEDIFF / DATEPART / DATETRUNC / DATENAME / DATE_BUCKET
    if fn_upper == "DATE_BUCKET" {
        if ctx.vars.server_level() < 160 {
            return Err(SqlError::new(
                195,
                15,
                10,
                "'DATE_BUCKET' is not a recognized built-in function name.",
            ));
        }
        return super::arity::lower_date_bucket(args, ctx, scope);
    }

    if fn_upper == "FORMAT" {
        return super::arity::lower_format(args, ctx, scope);
    }

    if matches!(fn_upper.as_str(), "PARSE" | "TRY_PARSE")
        && let [FunctionArg::Expr(value), FunctionArg::Expr(Expr::String { value: spec, .. }), culture @ ..] = args
    {
        return super::arity::lower_parse(&fn_upper, value, spec, culture.first(), ctx, scope);
    }

    if matches!(
        fn_upper.as_str(),
        "DATEADD" | "DATEDIFF" | "DATEDIFF_BIG" | "DATEPART" | "DATETRUNC" | "DATENAME"
    ) && !args.is_empty()
    {
        return lower_datepart_fn(&fn_upper, args, ctx, scope);
    }

    if fn_upper == "OBJECT_ID" && let [FunctionArg::Expr(name), rest @ ..] = args && rest.len() < 2 {
        let kind = match rest {
            [FunctionArg::Expr(kind)] => Some(kind),
            _ => None,
        };
        return super::object_names::object_id(name, kind, ctx, scope);
    }
    match (fn_upper.as_str(), args) {
        ("COL_LENGTH", [FunctionArg::Expr(table), FunctionArg::Expr(column)]) =>
            return super::object_names::table_property(&fn_upper, table, Some(column), ctx, scope),
        ("INDEX_COL", [FunctionArg::Expr(table), FunctionArg::Expr(index), FunctionArg::Expr(key)]) =>
            return super::object_names::index_column(table, index, key, ctx, scope),
        ("IDENT_CURRENT" | "IDENT_SEED" | "IDENT_INCR", [FunctionArg::Expr(table)]) =>
            return super::object_names::table_property(&fn_upper, table, None, ctx, scope),
        _ => {}
    }

    // T-SQL scalar UDF calls require a schema. An unqualified built-in
    // must not depend on a same-named UDF in the default schema.
    if name.schema_name().is_some()
        && let Some(bound) = lower_scalar_udf_call(name, args, ctx, scope)?
    {
        return Ok(bound);
    }

    if over.is_some() {
        if let Some(state) = match fn_upper.as_str() {
            "STRING_AGG" => Some(4),
            "APPROX_COUNT_DISTINCT" => Some(5),
            _ => None,
        } {
            return Err(SqlError::new(4113, 15, state, format!(
                "The function '{fn_upper}' is not a valid windowing function, and cannot be used with the OVER clause.")));
        }
        if distinct {
            return Err(SqlError::new(10759, 15, 1, "Use of DISTINCT is not allowed with the OVER clause."));
        }
    }

    if fn_upper == "CONTAINS" || fn_upper == "FREETEXT" {
        return lower_fulltext_predicate(&fn_upper, args, ctx, scope);
    }
    if name.parts.len() == 2 && name.parts[0].eq_ignore_ascii_case("$PARTITION") {
        let (sql_type, call) = crate::ddl::partitions::partition_call(ctx.conn, &name.parts[1])?;
        let value = match args {
            [FunctionArg::Expr(e)] => lower_expr(&Expr::Cast { expr: Box::new(e.clone()), sql_type, is_try: false }, ctx, scope)?,
            _ => return Err(SqlError::invalid_syntax("$PARTITION requires 1 argument.")),
        };
        return Ok(BoundExpr { sql: call(&value.sql), sql_type: SqlType::Int, nullable: false });
    }

    // Fallback: `col.method(args)` or `t.col.method(args)` parsed as FunctionCall
    if name.parts.len() == 4 {
        return Err(SqlError::new(344, 16, 1, format!(
            "Remote function reference '{}' is not allowed, and the column name '{}' could not be found or is ambiguous.",
            name.parts.join("."), name.parts[0])));
    }
    let on_node = || matches!(name.parts.as_slice(), [prefix @ .., column, _] if prefix.len() < 2
        && resolve_scope_col(prefix.last().map(String::as_str), column, scope, ctx).is_ok_and(|c| c.sql_type.is_clr()));
    if name.parts.len() >= 2 && (is_known_type_method(&fn_upper) || on_node()) {
        let mut col_parts = name.parts[..name.parts.len() - 1].to_vec();
        let target_expr = if col_parts.len() == 1 {
            Expr::Ident(col_parts.remove(0))
        } else {
            Expr::CompoundIdent(col_parts)
        };
        if let Ok(target_be) = lower_method_target(&target_expr, ctx, scope)
            && (target_be.sql_type.is_clr() || matches!(target_be.sql_type, SqlType::Xml | SqlType::Null | SqlType::UserDefined(_)))
        {
            let arg_exprs: Vec<Expr> = args
                .iter()
                .filter_map(|a| match a {
                    FunctionArg::Expr(e) => Some(e.clone()),
                    FunctionArg::Star => None,
                })
                .collect();
            return lower_method_call(&target_expr, target_be, name.table_name(), &arg_exprs, ctx, scope);
        }
    }
    // Only user-defined functions and the `sys.fn_` functions have a schema.
    if name.parts.len() >= 2 && !(name.schema_name().is_some_and(|schema| schema.eq_ignore_ascii_case("sys")) && fn_upper.starts_with("FN_")) {
        return Err(SqlError::new(4121, 16, 1, format!(
            "Cannot find either column \"{}\" or the user-defined function or aggregate \"{}\", or the name is ambiguous.",
            name.parts[0], name.display())));
    }

    if name.parts.len() == 1 && fn_upper == "UPDATE" && args.len() == 1 {
        let col_name = match &args[0] {
            FunctionArg::Expr(Expr::Ident(c)) | FunctionArg::Expr(Expr::QuotedIdent(c)) => {
                c.clone()
            }
            FunctionArg::Expr(Expr::CompoundIdent(parts)) => {
                parts.last().cloned().unwrap_or_default()
            }
            FunctionArg::Expr(Expr::String { value, .. }) => value.clone(),
            _ => {
                return Err(SqlError::invalid_syntax("UPDATE() expects a column identifier."));
            }
        };
        let p = ctx.push_param(SqlValue::String(col_name));
        return Ok(BoundExpr {
            sql: format!("tsql_trigger_update_col(?{p})"),
            sql_type: SqlType::Bit,
            nullable: false,
        });
    }
    if name.parts.len() == 1 && fn_upper == "COLUMNS_UPDATED" {
        return Ok(BoundExpr {
            sql: "tsql_columns_updated()".into(),
            sql_type: SqlType::VarBinary(Some(128)),
            nullable: false,
        });
    }

    let mut arg_sqls = Vec::with_capacity(args.len());
    let mut arg_types = Vec::with_capacity(args.len());
    let mut first_type = SqlType::Null;
    let mut arg_is_raw = Vec::with_capacity(args.len());
    let mut nullable_argument = false;
    let mut clr_in_concat = None;
    let mut nullable_iif_branch = false;
    let mut iif_values = super::Branches::default();
    let mut first_nullable = true;
    // Whether one of the values can be NULL, and the type of a leading constant.
    let mut coalesce_nullable = false;
    let mut coalesce_constant = None;
    for (position, a) in args.iter().enumerate() {
        match a {
            FunctionArg::Star => {
                if matches!(fn_upper.as_str(), "CHECKSUM" | "BINARY_CHECKSUM") {
                    for c in scope {
                        arg_sqls.push(c.sql_ref());
                        arg_types.push(c.sql_type.clone());
                        arg_is_raw.push(false);
                    }
                } else {
                    arg_sqls.push("*".into());
                    arg_types.push(SqlType::Null);
                    arg_is_raw.push(false);
                }
            }
            FunctionArg::Expr(e) => {
                let be = lower_expr(e, ctx, scope)?;
                nullable_iif_branch |= !arg_types.is_empty() && be.nullable;
                if fn_upper == "IIF" && position > 0 {
                    let condition = if position == 1 && let FunctionArg::Expr(condition) = &args[0] { crate::binder::truth(condition) } else { None };
                    iif_values.add(condition, &be);
                }
                nullable_argument |= be.nullable;
                if arg_types.is_empty() { first_nullable = be.nullable; }
                if fn_upper == "COALESCE" {
                    // Constant NULL operands affect type precedence but cannot be selected.
                    let mut input = e;
                    while let Expr::Cast { expr, .. } | Expr::Convert { expr, .. } = input {
                        input = expr;
                    }
                    if !matches!(input, Expr::Null) {
                        coalesce_nullable |= be.nullable;
                        let constant = match e {
                            Expr::Unary { op: UnaryOp::Minus | UnaryOp::Plus, expr } => expr,
                            other => other,
                        };
                        let constant = matches!(constant, Expr::Int(_) | Expr::Float(_) | Expr::String { .. } | Expr::Money(_) | Expr::Binary(_));
                        coalesce_constant.get_or_insert(constant.then(|| be.sql_type.clone()));
                    }
                }
                arg_is_raw.push(fn_upper == "JSON_MODIFY" && crate::binder::json_mark(e, &be.sql_type, true, ctx, scope) != crate::binder::JsonMark::None);
                let be = if matches!(fn_upper.as_str(), "MIN" | "MAX") && be.sql_type == SqlType::UniqueIdentifier {
                    BoundExpr { nullable: be.nullable, sql_type: SqlType::UniqueIdentifier, sql: be.into_order_sql() }
                } else if matches!(fn_upper.as_str(), "MIN" | "MAX") || distinct {
                    let mut key = be.with_key_collation();
                    if matches!(fn_upper.as_str(), "COUNT" | "COUNT_BIG") && matches!(key.sql_type, SqlType::VarBinary(_)) {
                        key.sql = format!("tsql_bin_key({})", key.sql);
                    }
                    key.sql.push_str(&unicode_order_suffix(&key.sql_type, projected_collation(e, ctx)));
                    key
                } else {
                    be
                };
                if position == 0 && matches!(e, Expr::Null) {
                    if fn_upper == "SUBSTRING" {
                        return Err(super::invalid_argument(&SqlType::Null, 0, "substring"));
                    }
                    if matches!(fn_upper.as_str(), "COUNT" | "COUNT_BIG" | "SUM" | "AVG" | "MIN" | "MAX") {
                        return Err(SqlError::new(8117, 16, 1, format!(
                            "Operand data type NULL is invalid for {} operator.", fn_upper.to_ascii_lowercase())));
                    }
                }
                argument_types::check(&fn_upper, position, args.len(), &be.sql_type)?;
                let mut be = be;
                if position == 0 && be.nullable && !ctx.quiet_nulls && notes_null(&fn_upper)
                    && (grouped || !matches!(fn_upper.as_str(), "MIN" | "MAX") || !leads_index(e, ctx))
                {
                    be.sql = format!("IFNULL({}, tsql_null_seen())", be.sql);
                    // A function hides the collation of a column.
                    if be.sql_type.is_string() {
                        let name = projected_collation(e, ctx).unwrap_or_else(|| pockettsql_types::Collation::of_database().name());
                        be.sql = format!("{} COLLATE {}", be.sql, pockettsql_types::collation::comparison_name(name, &be.sql_type));
                    }
                }
                let text = takes_text(&fn_upper, position);
                let concat = matches!(fn_upper.as_str(), "CONCAT" | "CONCAT_WS");
                if be.sql_type == SqlType::SqlVariant && !concat && (text || fn_upper == "SUBSTRING" && position == 0) {
                    return Err(match fn_upper.as_str() {
                        "CHARINDEX" if position == 1 => SqlError::implicit_variant("varchar"),
                        "TRIM" => super::invalid_variant_argument(position, "Trim"),
                        _ => super::invalid_variant_argument(position, &fn_upper.to_ascii_lowercase()),
                    });
                }
                if be.sql_type.is_clr() && text {
                    if !concat {
                        return Err(super::invalid_argument(&be.sql_type, position, &fn_upper.to_ascii_lowercase()));
                    }
                    clr_in_concat.get_or_insert_with(|| be.sql_type.sql_server_name());
                }
                if matches!(be.sql_type, SqlType::Geometry | SqlType::Geography) {
                    check_spatial_argument(&fn_upper, position, &be.sql_type, distinct)?;
                } else if !be.sql_type.is_comparable() {
                    check_large_argument(&fn_upper, position, &be.sql_type, text, distinct)?;
                }
                if position == 0 { first_type = be.sql_type.clone(); }
                // A binary value cannot be searched in text.
                if fn_upper == "CHARINDEX" && position == 1 && super::is_binary_value(&first_type) {
                    be.sql_type.validate_assignment_pair(&SqlType::VarBinary(Some(8000)))?;
                }
                let kept = concat && (be.sql_type == SqlType::SqlVariant || super::is_binary_value(&be.sql_type));
                // These two read binary values as UTF-16.
                let wide = matches!(fn_upper.as_str(), "QUOTENAME" | "UNICODE");
                let be = if wide && super::is_binary_value(&be.sql_type) {
                    let ty = SqlType::NVarChar(Some(4000));
                    BoundExpr { sql: super::branch_sql(be.sql, &be.sql_type, &ty), sql_type: ty, nullable: be.nullable }
                } else if text && !kept { be.text_argument() } else { be };
                arg_sqls.push(be.sql);
                arg_types.push(be.sql_type);
            }
        }
    }

    if matches!(
        fn_upper.as_str(),
        "PERCENTILE_CONT" | "PERCENTILE_DISC" | "APPROX_PERCENTILE_CONT" | "APPROX_PERCENTILE_DISC"
    ) {
        return lower_percentile_fn(&fn_upper, &arg_sqls, within_group, over, ctx, scope);
    }

    let mut base = lower_builtin_call(
        name,
        distinct,
        args,
        within_group,
        ignore_nulls,
        ctx,
        scope,
        &fn_upper,
        LoweredCallArgs {
            arg_sqls,
            arg_types,
            first_type,
            arg_is_raw,
            nullable_argument,
            clr_in_concat,
            nullable_iif_branch,
            iif_values,
            first_nullable,
            coalesce_nullable,
            coalesce_constant,
        },
    )?;

    if let Some(w) = over {
        apply_over_clause(&fn_upper, w, &mut base, ctx, scope)?;
    }
    if matches!(fn_upper.as_str(), "MIN" | "MAX") && base.sql_type == SqlType::UniqueIdentifier {
        base.sql = format!("tsql_guid_value({})", base.sql);
    }
    if fn_upper == "SUM" && base.sql_type == SqlType::Int {
        base.sql = format!("tsql_checked_int({})", base.sql);
    }

    Ok(base)
}

fn lower_scalar_udf_call(
    name: &ObjectName,
    args: &[FunctionArg],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<Option<BoundExpr>, SqlError> {
    let Some(module) = ctx.load_module(name, "FN")? else {
        return Ok(None);
    };
    let Stmt::CreateFunction(cf) = &module.definition else {
        return Ok(None);
    };
    let FunctionKind::Scalar { return_type, body } = &cf.kind else {
        return Ok(None);
    };
    if ctx.output_object.is_some() && !(cf.raw_sql.to_ascii_uppercase().contains("SCHEMABINDING")
        && module.definition.module_reads().iter().flat_map(|reads| &reads.scopes).all(|scope| scope.tables.is_empty()))
    {
        return Err(SqlError::new(345, 16, 1, format!(
            "Function '{}' is not allowed in the OUTPUT clause, because it performs user or system data access, or is assumed to perform this access. A function is assumed by default to perform data access if it is not schemabound.",
            name.display())));
    }
    let given: Vec<Expr> = args.iter().map(|arg| match arg {
        FunctionArg::Expr(e) => e.clone(),
        FunctionArg::Star => Expr::Null,
    }).collect();
    ctx.has_volatile_sysvar |= module.foreign;
    let values = crate::binder::function_arguments(name, &cf.params, &given, 2)?;
    let first = ctx.params.len();
    let mut arguments = Vec::with_capacity(values.len());
    for (param, value) in cf.params.iter().zip(&values) {
        let bound = lower_expr(value, ctx, scope)?;
        bound.sql_type.validate_assignment_pair(&param.sql_type)?;
        arguments.push(bound.sql);
    }
    let skipped: Vec<String> = if cf.null_on_null_input {
        arguments.iter().map(|sql| format!("({sql}) IS NULL")).collect()
    } else {
        Vec::new()
    };
    // A function that calls itself runs, and stops at the limit of 32 levels.
    // A function with EXECUTE AS must run under its own security context, never inlined.
    let called = name.display().name_key();
    if cf.execute_as.is_none() && skipped.is_empty() && !ctx.inlined.contains(&called) && values.iter().all(helpers::is_repeatable) {
        let system_type = |ty| pockettsql_catalog::resolve_sql_type_alias(ctx.conn, ty).map(|(ty, _)| ty);
        let mut types = HashMap::with_capacity(cf.params.len());
        let mut subst = Arguments::new(&values, |column| table_of_column(column, scope, ctx));
        for (p, value) in cf.params.iter().zip(&values) {
            let sql_type = system_type(&p.sql_type)?;
            types.insert(p.name.name_key(), sql_type.clone());
            subst.insert_argument(&p.name, value, |value| Expr::Cast { expr: Box::new(value), sql_type, is_try: false });
        }
        let returned = system_type(return_type)?;
        let mut subst = subst.for_body();
        // A query cannot stand in these places, but the call of a function can.
        let single = ctx.declares || ctx.grouping.is_some() || matches!(ctx.clause, Clause::GroupBy | Clause::Aggregate);
        if let Some(value) = extract_scalar_udf_return(body, &mut subst, &mut types).filter(|value| !(single && value.has_query())) {
            let result = Expr::Cast { expr: Box::new(value), sql_type: returned, is_try: false };
            let before = ctx.clone();
            ctx.drop_params(first);
            ctx.inlined.push(called);
            let lowered = lower_expr(&result, ctx, scope);
            ctx.inlined.pop();
            match lowered {
                // The body names an object that does not exist. That is an
                // error only when the function runs, so call it.
                Err(e) if matches!(e.number, 207 | 208 | 4121) => *ctx = before,
                // The server runs the body for a row, also when it needs no column.
                result => {
                    let value = result?;
                    return Ok(Some(BoundExpr { nullable: true, sql: format!("/*udf*/({})", value.sql), sql_type: value.sql_type }));
                }
            }
        }
    }
    module.require_local(name)?;
    let m = &module.meta;
    let mut sql_args = Vec::with_capacity(cf.params.len() + 2);
    let s_idx = ctx.push_param(SqlValue::String(m.schema_name.clone()));
    let n_idx = ctx.push_param(SqlValue::String(m.name.clone()));
    sql_args.push(format!("?{s_idx}"));
    sql_args.push(format!("?{n_idx}"));
    sql_args.extend(arguments);
    let mut sql = format!("tsql_eval_scalar_udf({})", sql_args.join(", "));
    if !skipped.is_empty() {
        sql = format!("(CASE WHEN {} THEN NULL ELSE {sql} END)", skipped.join(" OR "));
    }
    Ok(Some(BoundExpr {
        sql,
        sql_type: return_type.clone(),
        nullable: true,
    }))
}

struct LoweredCallArgs {
    arg_sqls: Vec<String>,
    arg_types: Vec<SqlType>,
    first_type: SqlType,
    arg_is_raw: Vec<bool>,
    nullable_argument: bool,
    clr_in_concat: Option<&'static str>,
    nullable_iif_branch: bool,
    iif_values: super::Branches,
    first_nullable: bool,
    coalesce_nullable: bool,
    coalesce_constant: Option<Option<SqlType>>,
}

#[allow(clippy::too_many_arguments)]
fn lower_builtin_call(
    name: &ObjectName,
    distinct: bool,
    args: &[FunctionArg],
    within_group: Option<&[OrderByExpr]>,
    ignore_nulls: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
    fn_upper: &str,
    lowered: LoweredCallArgs,
) -> Result<BoundExpr, SqlError> {
    let LoweredCallArgs {
        mut arg_sqls,
        mut arg_types,
        first_type,
        arg_is_raw,
        nullable_argument,
        clr_in_concat,
        nullable_iif_branch,
        iif_values,
        first_nullable,
        coalesce_nullable,
        coalesce_constant,
    } = lowered;
    let distinct_prefix = if distinct { "DISTINCT " } else { "" };

    // The other positions that take an integer or a float.
    let positions: &[(usize, SqlType)] = match fn_upper {
        "REPLICATE" | "LEFT" | "RIGHT" => &[(1, SqlType::Int)],
        "CHOOSE" => &[(0, SqlType::Int)],
        "OBJECT_NAME" | "OBJECT_SCHEMA_NAME" | "COL_NAME" | "STATS_DATE" => &[(0, SqlType::Int), (1, SqlType::Int)],
        "DB_NAME" | "TYPE_NAME" | "SCHEMA_NAME" | "USER_NAME" | "SUSER_NAME" | "FILE_NAME" | "OBJECT_DEFINITION"
        | "OBJECTPROPERTY" | "OBJECTPROPERTYEX" | "RAND" => &[(0, SqlType::Int)],
        "FILEGROUP_NAME" => &[(0, SqlType::SmallInt)],
        "PARSENAME" | "ROUND" => &[(1, SqlType::Int)],
        "OBJECT_ID" | "DB_ID" | "TYPE_ID" | "SCHEMA_ID" | "COL_LENGTH" | "INDEX_COL" | "HAS_DBACCESS" | "DATABASEPROPERTYEX" | "DATABASEPROPERTY" =>
            &const { [(0, SqlType::NVarChar(Some(128)))] },
        "SERVERPROPERTY" | "SESSIONPROPERTY" => &const { [(0, SqlType::VarChar(Some(128)))] },
        "SUSER_SNAME" => &const { [(0, SqlType::VarBinary(Some(85)))] },
        "STR" => &[(0, SqlType::Float)],
        "ATN2" | "POWER" | "LOG" => &[(1, SqlType::Float)],
        name if name.ends_with("FROMPARTS") => &const { [
            (0, SqlType::Int), (1, SqlType::Int), (2, SqlType::Int), (3, SqlType::Int), (4, SqlType::Int),
            (5, SqlType::Int), (6, SqlType::Int), (7, SqlType::Int), (8, SqlType::Int), (9, SqlType::Int),
        ] },
        _ => &[],
    };
    for (at, target) in positions {
        if let Some(ty) = arg_types.get(*at) {
            ty.validate_assignment_pair(target)?;
        }
    }
    // An id of another type becomes an integer.
    let ids = fn_upper.ends_with("FROMPARTS") || matches!(fn_upper, "OBJECT_NAME" | "OBJECT_SCHEMA_NAME" | "COL_NAME"
        | "STATS_DATE" | "DB_NAME" | "TYPE_NAME" | "SCHEMA_NAME" | "USER_NAME" | "SUSER_NAME" | "FILE_NAME" | "OBJECT_DEFINITION"
        | "OBJECTPROPERTY" | "OBJECTPROPERTYEX" | "RAND" | "FILEGROUP_NAME" | "PARSENAME" | "ROUND");
    for (at, target) in positions.iter().filter(|_| ids) {
        if let (Some(sql), Some(ty)) = (arg_sqls.get_mut(*at), arg_types.get_mut(*at))
            && !ty.widens_integer_to(target) && *ty != SqlType::Null
        {
            *sql = super::convert_sql(std::mem::take(sql), ty, target);
            *ty = target.clone();
        }
    }
    let refused = match fn_upper {
        "STR" => arg_types.iter().enumerate().skip(1).map(|(at, ty)| (ty, at)).find(|(ty, _)| !matches!(ty,
            SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Null)),
        _ => None,
    };
    if let Some((ty, at)) = refused {
        return Err(super::invalid_argument(ty, at, &fn_upper.to_ascii_lowercase()));
    }
    if let Some(ty) = arg_types.first() {
        let target = match fn_upper {
            "ABS" | "CEILING" | "FLOOR" | "ROUND" | "POWER" | "SIGN" | "SQRT" | "SQUARE" | "EXP" | "LOG" | "LOG10" | "SIN" | "COS"
            | "TAN" | "COT" | "ASIN" | "ACOS" | "ATAN" | "ATN2" | "DEGREES" | "RADIANS" => Some(SqlType::Float),
            "CHAR" | "NCHAR" | "SPACE" => Some(SqlType::Int),
            "YEAR" | "MONTH" | "DAY" => Some(SqlType::DateTime),
            _ => None,
        };
        if let Some(target) = target {
            ty.validate_assignment_pair(&target)?;
        }
        let number = ty.is_numeric() && *ty != SqlType::Bit || *ty == SqlType::Null;
        if matches!(fn_upper, "STDEV" | "STDEVP" | "VAR" | "VARP") && !number
            || fn_upper == "CHECKSUM_AGG" && !matches!(ty, SqlType::Int | SqlType::Null)
        {
            return Err(super::invalid_operand(ty, &fn_upper.to_ascii_lowercase()));
        }
    }
    // Text becomes a float before the function sees it.
    let floats: &[usize] = match fn_upper {
        "SQRT" | "SQUARE" | "EXP" | "LOG10" | "SIN" | "COS" | "TAN" | "COT" | "ASIN" | "ACOS" | "ATAN" | "DEGREES" | "RADIANS"
        | "STR" => &[0],
        "LOG" | "ATN2" => &[0, 1],
        "POWER" => &[1],
        _ => &[],
    };
    for at in floats {
        if let (Some(sql), Some(ty)) = (arg_sqls.get_mut(*at), arg_types.get_mut(*at)) && ty.is_string() {
            *sql = super::branch_sql(std::mem::take(sql), ty, &SqlType::Float);
            *ty = SqlType::Float;
        }
    }
    let offset = match fn_upper {
        "SWITCHOFFSET" => Some(SqlType::DateTimeOffset(7)),
        "TODATETIMEOFFSET" => Some(SqlType::DateTime2(7)),
        _ => None,
    };
    if let Some(target) = &offset && let Some(ty) = arg_types.first() {
        ty.validate_assignment_pair(target)?;
    }
    if matches!(fn_upper, "YEAR" | "MONTH" | "DAY" | "EOMONTH" | "SWITCHOFFSET" | "TODATETIMEOFFSET")
        && let (Some(sql), Some(ty)) = (arg_sqls.first_mut(), arg_types.first())
    {
        *sql = date_text(std::mem::take(sql), ty, false);
    }
    let whole = match fn_upper {
        "CHAR" | "NCHAR" => Some(0),
        "EOMONTH" => Some(1),
        "SWITCHOFFSET" | "TODATETIMEOFFSET" if arg_types.get(1).is_some_and(|ty| !ty.is_string()) => Some(1),
        _ => None,
    };
    if let Some(at) = whole && let (Some(sql), Some(ty)) = (arg_sqls.get_mut(at), arg_types.get(at)) {
        *sql = string_position(sql, ty);
    }
    if fn_upper == "JSON_CONTAINS" && ctx.vars.server_level() < 170 {
        return Err(SqlError::new(195, 15, 10, "'JSON_CONTAINS' is not a recognized built-in function name."));
    }
    let base = if let Some(simple) = try_lower_simple_udf(fn_upper, &arg_sqls) {
        let constructed = fn_upper.ends_with("FROMPARTS");
        BoundExpr { nullable: if constructed { nullable_argument } else { simple.nullable }, ..simple }
    } else {
        match fn_upper {
        "LEN" => {
            let [FunctionArg::Expr(input)] = args else {
                return Err(SqlError::new(174, 15, 1, "LEN requires 1 argument."));
            };
            let coll = projected_collation(input, ctx).unwrap_or_else(|| database_collation().name);
            BoundExpr {
                sql: format!("tsql_len({}, '{coll}')", arg_sqls[0]),
                sql_type: arg_types[0].length_result(),
                nullable: true,
            }
        }
        "ASCII" => {
            let [FunctionArg::Expr(input)] = args else {
                return Err(SqlError::new(174, 15, 1, "ASCII requires 1 argument."));
            };
            BoundExpr {
                sql: format!("tsql_ascii({}, {})", arg_sqls[0], helpers::code_page(input, ctx)),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "CHARINDEX" => {
            if !(2..=3).contains(&args.len()) {
                return Err(SqlError::new(174, 15, 1, "CHARINDEX requires 2 or 3 arguments."));
            }
            let operands = args[..2].iter().filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e),
                FunctionArg::Star => None,
            });
            let coll = helpers::comparison_collation(operands, "charindex", ctx)?;
            let coll = search_collation(&coll, &arg_types[..2]);
            let large = matches!(arg_types[1], SqlType::VarChar(None) | SqlType::NVarChar(None));
            let start = match arg_sqls.get(2) {
                Some(sql) if large => large_position(sql, &arg_types[2]),
                Some(sql) => string_position(sql, &arg_types[2]),
                None => "1".to_owned(),
            };
            BoundExpr {
                sql: format!("tsql_charindex({}, {}, {start}, '{coll}')", arg_sqls[0], arg_sqls[1]),
                sql_type: arg_types[1].length_result(),
                nullable: true,
            }
        }
        "PATINDEX" => {
            if arg_sqls.len() != 2 {
                return Err(SqlError::new(174, 15, 1, "The patindex function requires 2 argument(s)."));
            }
            let unicode = arg_types.iter().any(super::is_unicode);
            let function = if unicode { "tsql_patindex" } else { "tsql_patindex_ansi" };
            let coll = comparison_collation(args.iter().filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e),
                FunctionArg::Star => None,
            }), "patindex", ctx)?;
            BoundExpr {
                sql: format!("{function}({}, {}, '{coll}')", arg_sqls[0], arg_sqls[1]),
                sql_type: arg_types[1].length_result(),
                nullable: true,
            }
        }
        "NULLIF" if arg_sqls.len() == 2 => {
            if matches!(args[0], FunctionArg::Expr(Expr::Null)) {
                return Err(SqlError::new(4151, 16, 1, "The type of the first argument to NULLIF cannot be the NULL constant because the type of the first argument has to be known."));
            }
            let coll = args.iter().find_map(|a| match a {
                FunctionArg::Expr(e) => infer_expr_collation(e, ctx),
                _ => None,
            });
            let (sql_type, nullable) = nullif_metadata(args, &arg_types[0],
                coll.as_deref().unwrap_or_else(|| database_collation().name));
            let mut keys = arg_sqls.iter().zip(&arg_types).map(|(sql, ty)| BoundExpr {
                sql: sql.clone(), sql_type: ty.clone(), nullable: true,
            }).collect::<Vec<_>>();
            super::check_all_compared(plain_arguments(args), &keys)?;
            comparison_keys(&mut keys, coll, ctx)?;
            // Return the original value and not its key, which has no zeros at the end of a binary.
            let sql = if keys[0].sql != arg_sqls[0] || keys[0].sql_type != arg_types[0] || arg_types.iter().any(SqlType::is_decimal) {
                format!("CASE WHEN ({}) = ({}) THEN NULL ELSE {} END", keys[0].sql, keys[1].sql, arg_sqls[0])
            } else {
                format!("NULLIF({}, {})", keys[0].sql, keys[1].sql)
            };
            BoundExpr { sql, sql_type, nullable }
        }
        "CURRENT_DATE" => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'CURRENT_DATE' is not a recognized built-in function name.",
                ));
            }
            BoundExpr {
                sql: "tsql_current_date()".into(),
                sql_type: SqlType::Date,
                nullable: false,
            }
        }
        "REGEXP_LIKE" | "REGEXP_REPLACE" | "REGEXP_SUBSTR" | "REGEXP_INSTR" | "REGEXP_COUNT" => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    format!("'{fn_upper}' is not a recognized built-in function name."),
                ));
            }
            let (sql_fn, ty) = match fn_upper {
                "REGEXP_LIKE" => ("tsql_regexp_like", SqlType::Bit),
                "REGEXP_REPLACE" => ("tsql_regexp_replace", SqlType::NVarChar(None)),
                "REGEXP_SUBSTR" => ("tsql_regexp_substr", SqlType::NVarChar(None)),
                "REGEXP_INSTR" => ("tsql_regexp_instr", SqlType::Int),
                _ => ("tsql_regexp_count", SqlType::Int),
            };
            BoundExpr {
                sql: format!("{sql_fn}({})", arg_sqls.join(", ")),
                sql_type: ty,
                nullable: true,
            }
        }
        "VECTOR_DISTANCE" => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'VECTOR_DISTANCE' is not a recognized built-in function name.",
                ));
            }
            BoundExpr {
                sql: format!("tsql_vector_distance({})", arg_sqls.join(", ")),
                sql_type: SqlType::Float,
                nullable: true,
            }
        }
        "DB_NAME" => {
            if let Some(arg0) = arg_sqls.first() {
                BoundExpr {
                    sql: format!("(SELECT IIF(a.id = 0, tsql_db_name(), (SELECT name FROM __sys_databases_cache WHERE database_id = a.id LIMIT 1)) \
                        FROM (SELECT ({arg0}) AS id) a)"),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: true,
                }
            } else {
                BoundExpr {
                    sql: "tsql_db_name()".into(),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: true,
                }
            }
        }
        "DB_ID" => {
            if let Some(arg0) = arg_sqls.first() {
                BoundExpr {
                    sql: format!(
                        "(SELECT database_id FROM __sys_databases_cache WHERE name = ({arg0}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)"
                    ),
                    sql_type: SqlType::SmallInt,
                    nullable: true,
                }
            } else {
                BoundExpr {
                    sql: "(SELECT database_id FROM __sys_databases_cache WHERE name = tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)".into(),
                    sql_type: SqlType::SmallInt,
                    nullable: true,
                }
            }
        }
        "SUSER_SNAME" | "SUSER_NAME" => BoundExpr {
            sql: format!("tsql_suser_sname({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "FILEGROUP_NAME" => {
            let fg_id = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            BoundExpr {
                sql: format!("(CASE WHEN CAST(({fg_id}) AS INTEGER) = 1 THEN 'PRIMARY' ELSE NULL END)"),
                sql_type: SqlType::NVarChar(Some(128)),
                nullable: true,
            }
        }
        "FILEGROUP_ID" => {
            let fg_name = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            BoundExpr {
                sql: format!("(CASE WHEN ({fg_name}) COLLATE SQL_Latin1_General_CP1_CI_AS = 'PRIMARY' THEN 1 ELSE NULL END)"),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "INDEXKEY_PROPERTY" => {
            let oid = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            let iid = arg_sqls.get(1).map(|s| s.as_str()).unwrap_or("NULL");
            let kid = arg_sqls.get(2).map(|s| s.as_str()).unwrap_or("NULL");
            let prop = arg_sqls.get(3).map(|s| s.as_str()).unwrap_or("''");
            BoundExpr {
                sql: format!(
                    "(SELECT CASE LOWER(TRIM({prop})) \
                     WHEN 'columnid' THEN ic.column_id \
                     WHEN 'isdescending' THEN ic.is_descending_key \
                     ELSE NULL END \
                     FROM __sys_index_columns ic \
                     WHERE ic.object_id = ({oid}) AND ic.index_id = ({iid}) AND ic.key_ordinal = ({kid}) \
                     LIMIT 1)"
                ),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "STATS_DATE" => {
            let oid = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            let sid = arg_sqls.get(1).map(|s| s.as_str()).unwrap_or("NULL");
            let stats_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                ctx.conn,
                "__view_sys_stats",
                None,
            )?;
            BoundExpr {
                sql: format!(
                    "(CASE WHEN EXISTS (SELECT 1 FROM {stats_src} vs WHERE vs.object_id = ({oid}) AND vs.stats_id = ({sid})) \
                     THEN COALESCE((SELECT updated_at FROM __sys_table_stats ts WHERE ts.object_id = ({oid}) LIMIT 1), \
                                   (SELECT modify_date FROM __sys_tables t WHERE t.object_id = ({oid}) LIMIT 1)) \
                     ELSE NULL END)"
                ),
                sql_type: SqlType::DateTime,
                nullable: true,
            }
        }
        "ROWCOUNT_BIG" => {
            let val = match ctx.resolve_sys_var("ROWCOUNT") {
                Ok((_, SqlValue::Int(i))) => SqlValue::BigInt(i as i64),
                Ok((_, SqlValue::BigInt(b))) => SqlValue::BigInt(b),
                _ => SqlValue::BigInt(0),
            };
            let idx = ctx.push_param(val);
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::BigInt,
                nullable: false,
            }
        }
        "SCOPE_IDENTITY" => {
            ctx.has_volatile_sysvar = true;
            let val = match ctx.last_identity {
                Some(id) => SqlValue::BigInt(id),
                None => SqlValue::Null,
            };
            let idx = ctx.push_param(val);
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::Decimal {
                    precision: 38,
                    scale: 0,
                },
                nullable: true,
            }
        }
        "ERROR_NUMBER" | "ERROR_MESSAGE" | "ERROR_SEVERITY" | "ERROR_STATE"
        | "ERROR_PROCEDURE" | "ERROR_LINE" => lower_error_info_fn(fn_upper, ctx),
        "FORMATMESSAGE" if !arg_sqls.is_empty() => {
            let tmpl_expr = match arg_types.first() {
                Some(
                    SqlType::Int | SqlType::BigInt | SqlType::SmallInt | SqlType::TinyInt,
                ) => {
                    let msg_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                        ctx.conn,
                        "__view_sys_messages",
                        None,
                    )?;
                    format!(
                        "(SELECT text FROM {msg_src} WHERE message_id = ({}) LIMIT 1)",
                        arg_sqls[0]
                    )
                }
                Some(t) if t.is_string() => arg_sqls[0].clone(),
                _ => {
                    let msg_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                        ctx.conn,
                        "__view_sys_messages",
                        None,
                    )?;
                    format!(
                        "(SELECT CASE WHEN typeof(__v) IN ('integer','real') THEN (SELECT text FROM {msg_src} WHERE message_id = CAST(__v AS INTEGER) LIMIT 1) ELSE __v END FROM (SELECT ({}) AS __v))",
                        arg_sqls[0]
                    )
                }
            };
            let mut kinds = String::with_capacity(arg_types.len());
            for (i, (ty, arg)) in arg_types.iter().zip(args).enumerate().skip(1) {
                let literal = matches!(arg, FunctionArg::Expr(Expr::Float(_) | Expr::Int(_)));
                kinds.push(match ty {
                    SqlType::Int => 'i',
                    SqlType::TinyInt | SqlType::SmallInt => 's',
                    SqlType::BigInt => 'b',
                    _ if literal => 'o',
                    ty if pockettsql_types::message::accepts(ty) => 'v',
                    ty => return Err(pockettsql_types::message::refused_type(ty.sql_server_name(), i)),
                });
            }
            let mut call_args = Vec::with_capacity(arg_sqls.len() + 1);
            call_args.push(tmpl_expr);
            call_args.push(format!("'{kinds}'"));
            call_args.extend(arg_sqls.iter().skip(1).cloned());
            BoundExpr {
                sql: format!("tsql_formatmessage({})", call_args.join(", ")),
                sql_type: SqlType::NVarChar(Some(4000)),
                nullable: true,
            }
        }
        "HAS_DBACCESS" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT CASE WHEN EXISTS(SELECT 1 FROM __sys_databases_cache WHERE name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS) THEN 1 ELSE NULL END)",
                arg_sqls[0]
            ),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "USER_ID" => {
            let sql = if let Some(arg0) = arg_sqls.first() {
                format!(
                    "(SELECT principal_id FROM __sys_principals WHERE name = ({arg0}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)"
                )
            } else {
                let u_idx = ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
                format!(
                    "COALESCE((SELECT principal_id FROM __sys_principals WHERE name = (?{u_idx}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1)"
                )
            };
            BoundExpr {
                sql,
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "COL_NAME" if arg_sqls.len() >= 2 => {
            let cols_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                ctx.conn,
                "__view_sys_all_columns",
                None,
            )?;
            BoundExpr {
                sql: format!(
                    "(SELECT name FROM {cols_src} WHERE object_id = ({0}) AND column_id = ({1}) LIMIT 1)",
                    arg_sqls[0], arg_sqls[1]
                ),
                sql_type: SqlType::NVarChar(Some(128)),
                nullable: true,
            }
        }
        "APPLOCK_MODE" if arg_sqls.len() >= 3 => BoundExpr {
            sql: format!(
                "tsql_applock_mode({}, {}, {}, {})",
                arg_sqls[0], arg_sqls[1], arg_sqls[2], principal_id(&arg_sqls[0])
            ),
            sql_type: SqlType::NVarChar(Some(32)),
            nullable: true,
        },
        "APPLOCK_TEST" if arg_sqls.len() >= 4 => BoundExpr {
            sql: format!(
                "tsql_applock_test({}, {}, {}, {}, {})",
                arg_sqls[0], arg_sqls[1], arg_sqls[2], arg_sqls[3], principal_id(&arg_sqls[0])
            ),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "KEY_GUID" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT key_guid FROM __sys_symmetric_keys WHERE name = ({}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::UniqueIdentifier,
            nullable: true,
        },
        "CERT_ID" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT certificate_id FROM __sys_certificates WHERE name = ({}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "ASYMKEY_ID" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT asymmetric_key_id FROM __sys_asymmetric_keys WHERE name = ({}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "SIGNBYCERT" if arg_sqls.len() >= 2 => {
            let cid = &arg_sqls[0];
            let data = &arg_sqls[1];
            let thumb = format!(
                "(SELECT thumbprint FROM __sys_certificates WHERE certificate_id = ({cid}) LIMIT 1)"
            );
            let sql = if arg_sqls.len() >= 3 {
                format!("tsql_signbycert({thumb}, {cid}, {data}, {})", arg_sqls[2])
            } else {
                format!("tsql_signbycert({thumb}, {cid}, {data})")
            };
            BoundExpr {
                sql,
                sql_type: SqlType::VarBinary(Some(8000)),
                nullable: true,
            }
        }
        "VERIFYSIGNEDBYCERT" if arg_sqls.len() >= 3 => {
            let cid = &arg_sqls[0];
            let data = &arg_sqls[1];
            let sig = &arg_sqls[2];
            let thumb = format!(
                "(SELECT thumbprint FROM __sys_certificates WHERE certificate_id = ({cid}) LIMIT 1)"
            );
            BoundExpr {
                sql: format!("tsql_verifysignedbycert({thumb}, {cid}, {data}, {sig})"),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "ISNULL" => {
            let [first, replacement] = arg_types.as_slice() else {
                return Err(SqlError::new(174, 15, 1, "The isnull function requires 2 argument(s)."));
            };
            type_pair::check(Operation::IsNull, first, replacement)?;
            let target = match (first, replacement) {
                (SqlType::Null, SqlType::Null) => &SqlType::Int,
                (SqlType::Null, ty) => ty,
                (ty, _) => ty,
            };
            // ISNULL converts only the selected replacement, before any parent
            // expression observes it. Keep its source type off the first arm.
            let fallback = if *target == SqlType::SqlVariant && !matches!(replacement, SqlType::SqlVariant | SqlType::Null) {
                super::branch_sql(arg_sqls[1].clone(), replacement, target)
            } else if replacement != target && *replacement != SqlType::Null {
                let idx = ctx.push_param(SqlValue::String(target.serialize_spec()));
                let source = conversion_source(replacement, target);
                let value = match &args[0] {
                    FunctionArg::Expr(first) if target.is_ansi() && replacement.is_string() && !replacement.is_ansi() =>
                        format!("tsql_fit({}, {})", arg_sqls[1], helpers::code_page(first, ctx)),
                    _ => arg_sqls[1].clone(),
                };
                format!("tsql_convert(?{idx}, {value}, 0, 0{source})")
            } else {
                arg_sqls[1].clone()
            };
            // The server drops the replacement of a column that is not NULL. Otherwise
            // ISNULL is not lazy, unlike COALESCE, and `startup` tells them by the name.
            let dropped = !first_nullable
                && matches!(args[0], FunctionArg::Expr(Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_)));
            let function = if dropped { "COALESCE" } else { "ifnull" };
            BoundExpr {
                sql: format!("{function}({}, {fallback})", arg_sqls[0]),
                sql_type: target.clone(),
                nullable: first_nullable && replacement_nullable(&args[1], replacement, target, nullable_iif_branch),
            }
        }
        "COALESCE" => {
            if args.len() < 2 {
                return Err(SqlError::syntax("Incorrect syntax near ')'.", 1));
            }
            if args.iter().all(|a| matches!(a, FunctionArg::Expr(Expr::Null))) {
                return Err(SqlError::new(4127, 16, 1,
                    "At least one of the arguments to COALESCE must be an expression that is not the NULL constant."));
            }
            let packed = arg_types.contains(&SqlType::SqlVariant) && arg_types.iter().any(|ty| *ty != SqlType::SqlVariant);
            let converted = super::convert_branches(&mut arg_sqls, &mut arg_types)?;
            let fitted = super::fit_integer_literals(plain_arguments(args), &mut arg_types);
            let mut result = conditional_result(
                ctx, format!("COALESCE({})", arg_sqls.join(", ")), &arg_types, packed || converted || fitted || coalesce_nullable,
            );
            // The server sees that a constant ends the search, unless it converts the constant.
            if !packed && let Some(Some(ty)) = &coalesce_constant
                && (*ty == result.sql_type || ty.is_string() && result.sql_type.is_string()
                    || ty.is_decimal() && arg_types.iter().all(SqlType::is_decimal))
            {
                result.nullable = false;
                if matches!((ty, &result.sql_type), (SqlType::VarChar(Some(_)), SqlType::VarChar(Some(_))) | (SqlType::NVarChar(Some(_)), SqlType::NVarChar(Some(_)))) {
                    result.sql_type = ty.clone();
                }
            }
            let values = args.iter().filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e), FunctionArg::Star => None,
            });
            helpers::check_common_collation(values, &result.sql_type, "CASE", ctx)?;
            result
        }
        "IIF" if arg_sqls.len() >= 3 => {
            if args[1..3].iter().all(|a| matches!(a, FunctionArg::Expr(Expr::Null))) {
                return Err(super::null_case_error());
            }
            let converted = super::convert_branches(&mut arg_sqls[1..3], &mut arg_types[1..3])?;
            let fitted = super::fit_integer_literals(plain_arguments(&args[1..3]), &mut arg_types[1..3]);
            let mut result = conditional_result(
                ctx,
                format!("(CASE WHEN ({}) THEN ({}) ELSE ({}) END)", arg_sqls[0], arg_sqls[1], arg_sqls[2]),
                &arg_types[1..3],
                converted || fitted,
            );
            result.nullable = iif_values.nullable(true, &result.sql_type, result.nullable);
            if let Some(ty) = iif_values.known_type(&result.sql_type) {
                result.sql_type = ty;
            }
            result
        }
        "CHOOSE" => {
            super::convert_branches(&mut arg_sqls[1..], &mut arg_types[1..])?;
            super::fit_integer_literals(plain_arguments(&args[1..]), &mut arg_types[1..]);
            let index = string_position(&arg_sqls[0], &arg_types[0]);
            let branches: String = arg_sqls[1..].iter().enumerate()
                .map(|(i, sql)| format!(" WHEN {} THEN ({sql})", i + 1)).collect();
            conditional_result(ctx, format!("(CASE ({index}){branches} END)"), &arg_types[1..], true)
        }
        "DATALENGTH" => {
            let [FunctionArg::Expr(input)] = args else {
                return Err(SqlError::new(174, 15, 1, "DATALENGTH requires 1 argument."));
            };
            let ty = &arg_types[0];
            let arg = &arg_sqls[0];
            let sql = if *ty == SqlType::SqlVariant {
                format!("tsql_variant_datalength({arg})")
            } else if let SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. } = ty {
                format!("tsql_decimal_datalength({arg}, {scale})")
            } else if let Some(bytes) = ty.scalar_storage_bytes() {
                format!("CASE WHEN ({arg}) IS NULL THEN NULL ELSE {bytes} END")
            } else if matches!(ty, SqlType::VarChar(_) | SqlType::Char(_) | SqlType::Text) {
                let coll = projected_collation(input, ctx).unwrap_or_else(|| database_collation().name);
                format!("tsql_datalength_ansi({arg}, '{coll}')")
            } else {
                format!("tsql_datalength({arg})")
            };
            BoundExpr { sql, sql_type: ty.length_result(), nullable: true }
        }
        "SUBSTRING" | "LEFT" | "RIGHT" => {
            let substring = fn_upper == "SUBSTRING";
            if !((substring && args.len() == 3) || (args.len() == 2 && (!substring || ctx.vars.compat_level() >= 170))) {
                return Err(SqlError::new(174, 15, 1, format!("Invalid number of arguments to {fn_upper}.")));
            }
            let Some(FunctionArg::Expr(input)) = args.first() else {
                return Err(SqlError::new(174, 15, 1, format!("{fn_upper} requires an expression.")));
            };
            // The server folds a constant length when it compiles the statement.
            if let Some(FunctionArg::Expr(length)) = args.get(if substring { 2 } else { 1 })
                && known_int(length).is_some_and(|n| n < 0)
            {
                return Err(SqlError::new(536, 16, if substring { 8 } else { 6 }, format!(
                    "Invalid length parameter passed to the {} function.", fn_upper.to_ascii_lowercase())));
            }
            let coll = projected_collation(input, ctx).unwrap_or_else(|| database_collation().name);
            let domain = pockettsql_types::Collation::from_name(coll)
                .ok_or_else(|| SqlError::new(448, 16, 1, format!("Invalid {fn_upper} collation.")))?;
            let length = match args.get(if substring { 2 } else { 1 }) {
                Some(FunctionArg::Expr(Expr::Int(n))) => n.parse().ok(),
                _ => None,
            };
            let source = match &arg_types[0] {
                SqlType::Text => SqlType::VarChar(Some(8000)),
                SqlType::NText => SqlType::NVarChar(Some(4000)),
                SqlType::Image => SqlType::VarBinary(Some(8000)),
                ty if substring => ty.clone(),
                ty => ty.implicit_text_input(),
            };
            let sql_type = source.substring_result(length, domain)
                .ok_or_else(|| super::invalid_argument(&arg_types[0], 0, &fn_upper.to_ascii_lowercase()))?;
            let large = matches!(source, SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None));
            let position = if large { large_position } else { string_position };
            let inputs: Vec<_> = arg_sqls.iter().zip(&arg_types).enumerate()
                .map(|(i, (sql, ty))| if i == 0 { sql.clone() } else { position(sql, ty) })
                .collect();
            let narrow = !large && !is_unicode(&source);
            let sc = u8::from(domain.supplementary_characters()) | u8::from(narrow) << 1 | u8::from(large) << 2;
            let sql = if substring {
                format!("tsql_substring_collated({sc}, {})", inputs.join(", "))
            } else {
                let binary = u8::from(arg_types[0].is_binary());
                format!("tsql_{}({}, {sc}, {binary})", fn_upper.to_ascii_lowercase(), inputs.join(", "))
            };
            BoundExpr {
                sql,
                sql_type,
                nullable: true,
            }
        }
        "CONCAT" | "CONCAT_WS" => {
            let separated = fn_upper == "CONCAT_WS";
            let min = if separated { 3 } else { 2 };
            if !(min..=254).contains(&args.len()) {
                return Err(SqlError::new(189, 15, 1, format!(
                    "The {} function requires {min} to 254 arguments.", fn_upper.to_ascii_lowercase()
                )));
            }
            let operands = args.iter().filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e), _ => None,
            });
            let coll = comparison_collation(operands, "concat", ctx)?;
            let unicode = arg_types.iter().any(super::is_unicode);
            if let Some(name) = clr_in_concat {
                return Err(SqlError::implicit_conversion(name, if unicode { "nvarchar" } else { "varchar" }));
            }
            if arg_types.contains(&SqlType::SqlVariant) {
                return Err(SqlError::implicit_variant(if unicode { "nvarchar" } else { "varchar" }));
            }
            // The bytes of a binary value are characters of the result type.
            for (sql, ty) in arg_sqls.iter_mut().zip(&mut arg_types).filter(|(_, ty)| super::is_binary_value(ty)) {
                let width = match ty { SqlType::Binary(n) => Some(*n), SqlType::VarBinary(n) => *n, _ => Some(8) };
                let text = if unicode { SqlType::NVarChar(width.map(|n| n.div_ceil(2))) } else { SqlType::VarChar(width) };
                *sql = branch_sql(std::mem::take(sql), ty, &text);
                *ty = text;
            }
            let sql_type = SqlType::concat_result(&arg_types, separated);
            let binary: String = arg_types.iter().map(|t| if t.is_binary() { '1' } else { '0' }).collect();
            BoundExpr {
                sql: format!("tsql_concat_typed({}, '{sql_type}', '{coll}', '{binary}', {})",
                    u8::from(separated), arg_sqls.join(", ")),
                sql_type, nullable: false,
            }
        }
        ".SET" => return super::helpers::lower_mutation(args, arg_types, arg_sqls),
        ".WRITE" => {
            let [FunctionArg::Expr(Expr::Ident(column)), ..] = args else {
                return Err(SqlError::internal("The column of a .WRITE clause is missing."));
            };
            let ty = arg_types[0].clone();
            if !matches!(ty, SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None)) {
                return Err(SqlError::new(258, 15, 1, format!("Cannot call methods on {}.", ty.sql_server_name())));
            }
            arg_types[1].validate_assignment_pair(&ty)?;
            let value = if arg_types[1] == ty { arg_sqls[1].clone() } else {
                let hint = super::conversion_source(&arg_types[1], &ty);
                format!("tsql_convert('{}', {}, 0, 0{hint})", ty.serialize_spec(), arg_sqls[1])
            };
            let name = column.replace('\'', "''");
            BoundExpr {
                sql: format!("tsql_write_part({}, {value}, {}, {}, '{name}')", arg_sqls[0],
                    string_position(&arg_sqls[2], &arg_types[2]), string_position(&arg_sqls[3], &arg_types[3])),
                sql_type: ty, nullable: true,
            }
        }
        "STUFF" => {
            let [FunctionArg::Expr(source), FunctionArg::Expr(start), FunctionArg::Expr(len), FunctionArg::Expr(_)] = args else {
                return Err(SqlError::new(174, 15, 1, "STUFF requires 4 arguments."));
            };
            let coll = projected_collation(source, ctx).unwrap_or_else(|| database_collation().name);
            let domain = pockettsql_types::Collation::from_name(coll)
                .ok_or_else(|| SqlError::new(448, 16, 1, "Invalid STUFF collation."))?;
            let literal = |e: &Expr| known_int(e).map(i64::from);
            let sql_type = arg_types[0].stuff_result(&arg_types[3], literal(start), literal(len), domain);
            let large = matches!(arg_types[0], SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None));
            let position = if large { large_position } else { string_position };
            let inputs = [arg_sqls[0].clone(), position(&arg_sqls[1], &arg_types[1]),
                position(&arg_sqls[2], &arg_types[2]), arg_sqls[3].clone()];
            let binary = u8::from(arg_types[0].is_binary());
            let replacement = u8::from(arg_types[3].is_binary());
            BoundExpr {
                sql: format!("tsql_stuff({}, '{coll}', '{sql_type}', {binary}, {replacement})", inputs.join(", ")),
                sql_type, nullable: true,
            }
        }
        "TIMEFROMPARTS" | "DATETIME2FROMPARTS" | "DATETIMEOFFSETFROMPARTS" => {
            let (name, count) = match fn_upper {
                "TIMEFROMPARTS" => ("time", 5),
                "DATETIME2FROMPARTS" => ("datetime2", 8),
                _ => ("datetimeoffset", 10),
            };
            if args.len() != count {
                return Err(SqlError::new(174, 15, 1, format!(
                    "The {} function requires {count} argument(s).", fn_upper.to_ascii_lowercase())));
            }
            let Some(FunctionArg::Expr(Expr::Int(scale))) = args.last() else {
                return Err(SqlError::new(10760, 16, 1, format!(
                    "Scale argument is not valid. Valid expressions for data type {name} scale argument are integer constants and integer constant expressions.")));
            };
            let scale = scale.parse::<u8>().ok().filter(|n| *n <= 7).ok_or_else(|| {
                SqlError::new(1002, 16, 2, format!("Line 1: Specified scale {scale} is invalid."))
            })?;
            BoundExpr {
                sql: format!("tsql_{}({})", fn_upper.to_ascii_lowercase(), arg_sqls.join(", ")),
                sql_type: match name {
                    "time" => SqlType::Time(scale),
                    "datetime2" => SqlType::DateTime2(scale),
                    _ => SqlType::DateTimeOffset(scale),
                },
                nullable: nullable_argument,
            }
        }
        "SWITCHOFFSET" | "TODATETIMEOFFSET" => {
            let sql_type = match arg_types.first() {
                Some(SqlType::Date) | None => SqlType::DateTimeOffset(7),
                Some(ty) => ty.with_offset(),
            };
            BoundExpr {
                sql: format!("tsql_{}({})", fn_upper.to_ascii_lowercase(), arg_sqls.join(", ")),
                sql_type,
                nullable: true,
            }
        }
        "STR" if !arg_sqls.is_empty() => {
            let width = match args.get(1) {
                None => 10,
                Some(FunctionArg::Expr(e)) => known_int(e).map_or(8000, |n| u16::try_from(n.clamp(1, 8000)).unwrap_or(8000)),
                Some(FunctionArg::Star) => 8000,
            };
            BoundExpr {
                sql: format!("tsql_str({})", arg_sqls.join(", ")),
                sql_type: SqlType::VarChar(Some(width)),
                nullable: true,
            }
        }
        "REPLICATE" | "SPACE" => {
            let space = fn_upper == "SPACE";
            let idx = usize::from(!space);
            if args.len() != idx + 1 || arg_sqls.len() != args.len() {
                return Err(SqlError::new(174, 15, 1, format!("Invalid number of arguments to {fn_upper}.")));
            }
            let copies = match &args[idx] {
                FunctionArg::Expr(Expr::Int(n)) => n.parse().ok(),
                FunctionArg::Expr(Expr::Unary { op: UnaryOp::Minus, expr }) if matches!(**expr, Expr::Int(_)) => Some(0),
                _ => None,
            };
            let large = !space && matches!(arg_types[0], SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None));
            let position = if large { large_position } else { string_position };
            let count = position(&arg_sqls[idx], &arg_types[idx]);
            let (sql, sql_type) = if space {
                let width = copies.unwrap_or(8000).clamp(1, 8000);
                (format!("tsql_space({count})"), SqlType::VarChar(Some(u16::try_from(width).unwrap_or(8000))))
            } else {
                let coll = match &args[0] {
                    FunctionArg::Expr(e) => projected_collation(e, ctx),
                    _ => None,
                }.unwrap_or_else(|| database_collation().name);
                let ty = arg_types[0].replicate_result(copies);
                let binary = u8::from(arg_types[0].is_binary());
                (format!("tsql_replicate({}, {count}, '{ty}', '{coll}', {binary})", arg_sqls[0]), ty)
            };
            BoundExpr { sql, sql_type, nullable: true }
        }
        "REPLACE" => {
            let [source, pattern, replacement] = arg_types.as_slice() else {
                return Err(SqlError::new(174, 15, 1, "REPLACE requires 3 arguments."));
            };
            let coll = match &args[0] {
                FunctionArg::Expr(e) => projected_collation(e, ctx),
                _ => None,
            }.unwrap_or_else(|| database_collation().name);
            let coll = search_collation(coll, &arg_types);
            let sql_type = source.replace_result(pattern, replacement);
            BoundExpr {
                sql: format!("tsql_replace_collated({}, '{coll}', '{sql_type}')", arg_sqls.join(", ")),
                sql_type,
                nullable: true,
            }
        }
        "TRANSLATE" => {
            let coll = helpers::comparison_collation(plain_arguments(args), "translate", ctx)?;
            BoundExpr {
                sql: format!("tsql_translate({}, '{coll}')", arg_sqls.join(", ")),
                sql_type: match arg_types.first() {
                    Some(large @ (SqlType::VarChar(None) | SqlType::NVarChar(None))) => large.clone(),
                    _ if arg_types.iter().any(is_unicode) => SqlType::NVarChar(Some(4000)),
                    _ => SqlType::VarChar(Some(8000)),
                },
                nullable: true,
            }
        }
        "CHANGE_TRACKING_MIN_VALID_VERSION" => {
            if arg_types.first() == Some(&SqlType::Null) {
                return Err(super::invalid_argument(&SqlType::Null, 0, "change_tracking_min_valid_version"));
            }
            let oid_sql = arg_sqls.first().map(String::as_str).unwrap_or("0");
            BoundExpr {
                sql: format!("(SELECT min_valid_version FROM __sys_ct_tables WHERE object_id = ({oid_sql}))"),
                sql_type: SqlType::BigInt,
                nullable: true,
            }
        }
        "UPPER" | "LOWER" => {
            let collation = match args.first() {
                Some(FunctionArg::Expr(e)) => projected_collation(e, ctx),
                _ => None,
            }.and_then(pockettsql_types::Collation::from_name).unwrap_or_else(pockettsql_types::Collation::of_database);
            let rules = collation.case_rules();
            let udf = if fn_upper == "UPPER" { "tsql_upper" } else { "tsql_lower" };
            let input = arg_sqls.first().map(String::as_str).unwrap_or("NULL");
            BoundExpr {
                sql: format!("{udf}({input}, {rules})"),
                sql_type: varying_text(arg_types.first()),
                nullable: true,
            }
        }
        "LTRIM" | "RTRIM" | "TRIM" => BoundExpr {
            sql: format!("{fn_upper}({})", arg_sqls.join(", ")),
            sql_type: varying_text(arg_types.first()),
            nullable: true,
        },
        "SOUNDEX" | "DIFFERENCE" => {
            // The function reads ANSI text.
            let inputs: Vec<String> = arg_sqls.iter().zip(&arg_types).zip(plain_arguments(args)).map(|((sql, ty), e)|
                if is_unicode(ty) { format!("tsql_fit({sql}, {})", helpers::code_page(e, ctx)) } else { sql.clone() }).collect();
            BoundExpr {
                sql: format!("tsql_{}({})", fn_upper.to_ascii_lowercase(), inputs.join(", ")),
                sql_type: if fn_upper == "SOUNDEX" { SqlType::VarChar(Some(5)) } else { SqlType::Int },
                nullable: true,
            }
        }
        "REVERSE" if arg_sqls.len() == 1 => BoundExpr {
            sql: format!("tsql_reverse({})", arg_sqls[0]),
            sql_type: varying_text(arg_types.first()),
            nullable: true,
        },
        "YEAR" | "MONTH" | "DAY" if arg_sqls.len() == 1 => {
            let part = fn_upper.to_ascii_lowercase();
            let sql = if matches!(arg_types[0], SqlType::Time(_)) {
                format!("tsql_datepart_error(9810, 3, 'The datepart {part} is not supported by date function datepart for data type time.', {})", arg_sqls[0])
            } else {
                format!("tsql_datepart('{part}', {})", arg_sqls[0])
            };
            BoundExpr { sql, sql_type: SqlType::Int, nullable: true }
        }
        // SQL Server advertises nullable result metadata for COUNT and
        // ranking functions even when a particular result cannot be NULL.
        "COUNT" => BoundExpr {
            sql: format!("COUNT({distinct_prefix}{})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "COUNT_BIG" => BoundExpr {
            sql: format!("COUNT({distinct_prefix}{})", arg_sqls.join(", ")),
            sql_type: SqlType::BigInt,
            nullable: true,
        },
        "SUM" | "AVG" | "MIN" | "MAX" => {
            let input = arg_types.first().cloned().unwrap_or(SqlType::Int);
            if !input.accepts_aggregate(fn_upper) {
                return Err(super::invalid_operand(&input, &fn_upper.to_ascii_lowercase()));
            }
            let ty = match fn_upper {
                "SUM" | "AVG" => input.sum_or_average_type(fn_upper == "AVG"),
                _ => input.clone(),
            };
            let func = match (fn_upper, &input) {
                ("AVG", SqlType::BigInt) => "tsql_avg_bigint",
                ("AVG", ty) if ty.is_integer() => "tsql_avg_int",
                ("AVG", SqlType::Money | SqlType::SmallMoney) => "tsql_avg_money",
                ("AVG", ty) if ty.is_decimal() => "tsql_avg_decimal",
                ("SUM", SqlType::BigInt) => "tsql_sum_bigint",
                ("SUM", ty) if ty.is_integer() => "tsql_sum_int",
                ("SUM", SqlType::Money | SqlType::SmallMoney) => "tsql_sum_money",
                ("SUM", ty) if ty.is_decimal() => "tsql_sum_decimal",
                _ => fn_upper,
            };
            BoundExpr {
                sql: format!("{func}({distinct_prefix}{})", arg_sqls.join(", ")),
                sql_type: ty,
                nullable: true,
            }
        }
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" => BoundExpr {
            sql: format!("{fn_upper}()"),
            sql_type: SqlType::BigInt,
            nullable: true,
        },
        "NTILE" => BoundExpr {
            sql: format!("NTILE({})", arg_sqls.join(", ")),
            sql_type: SqlType::BigInt,
            nullable: true,
        },
        "PERCENT_RANK" | "CUME_DIST" => BoundExpr {
            sql: format!("{fn_upper}()"),
            sql_type: SqlType::Float,
            nullable: true,
        },
        "STRING_ESCAPE" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_string_escape({}, {})", arg_sqls[0], arg_sqls[1]),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "FN_VARBINTOHEXSTR" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!("tsql_varbintohexstr({})", arg_sqls[0]),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "FN_VARBINTOHEXSUBSTRING" if arg_sqls.len() >= 4 => BoundExpr {
            sql: format!(
                "tsql_varbintohexsubstring({}, {}, {}, {})",
                arg_sqls[0], arg_sqls[1], arg_sqls[2], arg_sqls[3]
            ),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "COLLATIONPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_collation_variant({}, {})", arg_sqls[0], arg_sqls[1]),
            sql_type: SqlType::SqlVariant,
            nullable: true,
        },
        "TYPEPROPERTY" if arg_sqls.len() >= 2 => super::object_names::type_property(&arg_sqls[0], &arg_sqls[1], ctx),
        "ASSEMBLYPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_assemblyproperty({}, {})", arg_sqls[0], arg_sqls[1]),
            sql_type: SqlType::NVarChar(Some(256)),
            nullable: true,
        },
        "LOGINPROPERTY" if arg_sqls.len() >= 2 => {
            let sp_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                ctx.conn,
                "__view_sys_server_principals",
                None,
            )?;
            BoundExpr {
                sql: format!(
                    "(CASE WHEN (({0}) IS NULL OR ({1}) IS NULL OR NOT (({0}) = tsql_suser_sname() COLLATE SQL_Latin1_General_CP1_CI_AS OR EXISTS(SELECT 1 FROM {sp_src} sp WHERE sp.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS) OR EXISTS(SELECT 1 FROM __sys_principals p WHERE p.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS))) THEN NULL \
                     WHEN UPPER(TRIM(({1}))) IN ('ISLOCKED', 'ISEXPIRED', 'ISMUSTCHANGE', 'BADPASSWORDCOUNT', 'HISTORYLENGTH', 'DAYSUNTILEXPIRATION') THEN 0 \
                     WHEN UPPER(TRIM(({1}))) = 'PASSWORDLASTSETTIME' THEN tsql_getdate() \
                     ELSE NULL END)",
                    arg_sqls[0], arg_sqls[1]
                ),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "CHECKSUM" | "BINARY_CHECKSUM" => {
            let binary = fn_upper == "BINARY_CHECKSUM";
            let star = args.iter().any(|a| matches!(a, FunctionArg::Star));
            let mut sql = format!("tsql_typed_checksum({}", i32::from(binary));
            for (i, (value, ty)) in arg_sqls.iter().zip(&arg_types).enumerate() {
                let expr = args.get(i).filter(|_| !star).and_then(|a| match a {
                    FunctionArg::Expr(e) => Some(e),
                    FunctionArg::Star => None,
                });
                // XML has no part in the sum of BINARY_CHECKSUM.
                if binary && *ty == SqlType::Xml {
                    continue;
                }
                if matches!(expr, Some(Expr::Null)) {
                    if binary {
                        continue;
                    }
                    let mut error = super::invalid_argument(&SqlType::Null, i, "checksum");
                    error.state = 4;
                    return Err(error);
                }
                let collation = expr.filter(|_| ty.is_string()).and_then(|e| helpers::text_semantics(e, ctx).collation)
                    .unwrap_or(pockettsql_types::Collation::of_database().name());
                sql.push_str(&format!(", '{}', '{collation}', ({value})", ty.serialize_spec()));
            }
            sql.push(')');
            if binary && arg_types.iter().all(|ty| *ty == SqlType::Xml) {
                return Err(SqlError::new(8184, 16, 1,
                    "Error in binarychecksum. There are no comparable columns in the binarychecksum input."));
            }
            BoundExpr { sql, sql_type: SqlType::Int, nullable: true }
        }
        "CHECKSUM_AGG" => BoundExpr {
            sql: format!("tsql_checksum_agg({distinct_prefix}{})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "JSON_VALUE" | "JSON_QUERY" | "JSON_PATH_EXISTS" => {
            let large = matches!(arg_types[0], SqlType::NVarChar(None) | SqlType::VarChar(None));
            // Any other text is read as nvarchar(4000).
            if matches!(arg_types[0], SqlType::VarChar(Some(4001..)) | SqlType::Char(4001..)) {
                arg_sqls[0] = format!("substr({}, 1, 4000)", arg_sqls[0]);
            }
            let path = arg_sqls.get(1).map_or("'$'", String::as_str);
            let bound = BoundExpr {
                sql: format!("tsql_{}({}, {path}, {})", fn_upper.to_ascii_lowercase(), arg_sqls[0], if large { 2 } else { 1 }),
                sql_type: match fn_upper {
                    "JSON_PATH_EXISTS" => SqlType::Int,
                    "JSON_QUERY" if large => SqlType::NVarChar(None),
                    _ => SqlType::NVarChar(Some(4000)),
                },
                nullable: true,
            };
            if args.iter().all(|arg| matches!(arg, FunctionArg::Expr(e) if crate::binder::is_folded(e))) {
                check_folded(&bound, ctx)?;
            }
            bound
        }
        "JSON_MODIFY" => {
            let raw = arg_is_raw.get(2).copied().unwrap_or(false);
            let value = BoundExpr { sql: arg_sqls[2].clone(), sql_type: arg_types[2].clone(), nullable: true };
            // A real is written as a float.
            let value = if value.sql_type == SqlType::Real { BoundExpr { sql_type: SqlType::Float, ..value } } else { value };
            let sql = format!("tsql_json_modify({}, {}, {})", arg_sqls[0], arg_sqls[1], super::json_cell(&value, raw));
            BoundExpr {
                sql,
                sql_type: SqlType::NVarChar(None),
                nullable: true,
            }
        }
        "TYPE_NAME" if !arg_sqls.is_empty() => super::object_names::type_name(&arg_sqls[0], ctx),
        "TYPE_ID" if !arg_sqls.is_empty() => super::object_names::type_id(&arg_sqls[0], ctx),
        "FILE_NAME" if !arg_sqls.is_empty() => {
            let files_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                ctx.conn,
                "__view_sys_database_files",
                None,
            )?;
            BoundExpr {
                sql: format!(
                    "(SELECT name FROM {files_src} WHERE file_id = ({0}) LIMIT 1)",
                    arg_sqls[0]
                ),
                sql_type: SqlType::NVarChar(Some(128)),
                nullable: true,
            }
        }
        "FILE_IDEX" if !arg_sqls.is_empty() => {
            let files_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                ctx.conn,
                "__view_sys_database_files",
                None,
            )?;
            BoundExpr {
                sql: format!(
                    "(SELECT file_id FROM {files_src} WHERE name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                    arg_sqls[0]
                ),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "FILEPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!(
                "(CASE WHEN ({0}) IS NULL THEN NULL ELSE CASE LOWER(TRIM(({1}))) WHEN 'isprimaryfile' THEN 1 WHEN 'islogfile' THEN 0 WHEN 'isreadonly' THEN 0 WHEN 'spaceused' THEN 128 ELSE 0 END END)",
                arg_sqls[0], arg_sqls[1]
            ),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "FILEGROUPPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!(
                "(CASE LOWER(TRIM(({1}))) WHEN 'isdefault' THEN CASE WHEN LOWER(TRIM(({0}))) = 'primary' THEN 1 ELSE 0 END WHEN 'isreadonly' THEN 0 WHEN 'isuserdefinedfg' THEN 0 ELSE NULL END)",
                arg_sqls[0], arg_sqls[1]
            ),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "GETANSINULL" => BoundExpr {
            sql: "1".into(),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "ROLE_ID" => {
            let sql = if let Some(arg) = arg_sqls.first() {
                let dp_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                    ctx.conn,
                    "__view_sys_database_principals",
                    None,
                )?;
                format!(
                    "(CASE LOWER(TRIM(({arg}))) WHEN 'public' THEN 0 WHEN 'db_owner' THEN 16384 WHEN 'db_accessadmin' THEN 16385 WHEN 'db_securityadmin' THEN 16386 WHEN 'db_ddladmin' THEN 16387 WHEN 'db_backupoperator' THEN 16389 WHEN 'db_datareader' THEN 16390 WHEN 'db_datawriter' THEN 16391 WHEN 'db_denydatareader' THEN 16392 WHEN 'db_denydatawriter' THEN 16393 ELSE (SELECT principal_id FROM {dp_src} WHERE type = 'R' AND LOWER(name) = LOWER(TRIM(({arg}))) LIMIT 1) END)"
                )
            } else {
                "0".into()
            };
            BoundExpr {
                sql,
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "DEFAULT_DOMAIN" => BoundExpr {
            sql: "'POCKETTSQL'".into(),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: false,
        },
        "PERMISSIONS" => BoundExpr {
            sql: "2147483647".into(),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "FULLTEXTCATALOGPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!(
                "(CASE WHEN ({0}) IS NULL THEN NULL ELSE CASE LOWER(TRIM(({1}))) WHEN 'populatestatus' THEN 0 WHEN 'itemcount' THEN 0 WHEN 'indexsize' THEN 0 WHEN 'uniquekeycount' THEN 0 WHEN 'accentsensitivity' THEN 1 ELSE NULL END END)",
                arg_sqls[0], arg_sqls[1]
            ),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "FN_SYSPOLICY_IS_AUTOMATION_ENABLED" => BoundExpr {
            sql: "0".into(),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "OBJECT_DEFINITION" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT CASE WHEN tsql_can_see_def(object_id) = 1 THEN definition ELSE NULL END FROM __sys_modules WHERE object_id = ({}) AND tsql_can_see_object(object_id) = 1 LIMIT 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "OBJECT_NAME" | "OBJECT_SCHEMA_NAME" if !arg_sqls.is_empty() =>
            super::object_names::object_name(fn_upper == "OBJECT_SCHEMA_NAME", args, &arg_sqls, ctx),
        "DATABASE_PRINCIPAL_ID" => {
            let sql = if let Some(arg) = arg_sqls.first() {
                principal_id(arg)
            } else {
                let u_idx = ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
                format!(
                    "COALESCE((SELECT principal_id FROM __sys_principals WHERE name = ?{u_idx} COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1)"
                )
            };
            BoundExpr {
                sql,
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "BASE64_ENCODE" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!("tsql_base64_encode({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarChar(None),
            nullable: true,
        },
        "BASE64_DECODE" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!("tsql_base64_decode({})", arg_sqls[0]),
            sql_type: SqlType::VarBinary(None),
            nullable: true,
        },
        "CURRENT_TIMEZONE" => BoundExpr {
            sql: "'(UTC+00:00) Coordinated Universal Time'".into(),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: false,
        },
        "CURRENT_TIMEZONE_ID" => BoundExpr {
            sql: "'UTC'".into(),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: false,
        },
        "ORIGINAL_DB_NAME" => BoundExpr {
            sql: "tsql_db_name()".into(),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: false,
        },
        "FILE_ID" if !arg_sqls.is_empty() => {
            let files_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                ctx.conn,
                "__view_sys_database_files",
                None,
            )?;
            BoundExpr {
                sql: format!(
                    "(SELECT file_id FROM {files_src} WHERE name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                    arg_sqls[0]
                ),
                sql_type: SqlType::SmallInt,
                nullable: true,
            }
        }
        "USER_SID" => BoundExpr {
            sql: "X'01'".into(),
            sql_type: SqlType::VarBinary(Some(85)),
            nullable: true,
        },
        "KEY_ID" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT symmetric_key_id FROM __sys_symmetric_keys WHERE name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "KEY_NAME" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT name FROM __sys_symmetric_keys WHERE key_guid = ({0}) OR CAST(symmetric_key_id AS TEXT) = CAST(({0}) AS TEXT) LIMIT 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "CERTPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!(
                "(SELECT CASE UPPER(TRIM(({1}))) WHEN 'SUBJECT' THEN subject WHEN 'EXPIRYDATE' THEN expiry_date WHEN 'STARTDATE' THEN start_date ELSE NULL END FROM __sys_certificates WHERE certificate_id = ({0}) LIMIT 1)",
                arg_sqls[0], arg_sqls[1]
            ),
            sql_type: SqlType::NVarChar(Some(4000)),
            nullable: true,
        },
        "CHANGE_TRACKING_IS_COLUMN_IN_MASK" if arg_sqls.len() >= 2 => BoundExpr {
            sql: if arg_types[0] == SqlType::Null {
                return Err(super::invalid_argument(&SqlType::Null, 0, "change_tracking_is_column_in_mask"));
            } else { format!("tsql_ct_in_mask({}, {})", arg_sqls[0], arg_sqls[1]) },
            sql_type: SqlType::Int,
            nullable: true,
        },
        "COLUMNPROPERTY" if arg_sqls.len() >= 3 => {
            let cols_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                ctx.conn,
                "__view_sys_all_columns",
                None,
            )?;
            BoundExpr {
                sql: format!(
                    "(SELECT CASE UPPER(({2})) WHEN 'COLUMNID' THEN c.column_id WHEN 'PRECISION' THEN CASE WHEN c.max_length = -1 THEN -1 WHEN c.system_type_id IN (231, 239) THEN c.max_length / 2 WHEN c.system_type_id IN (165, 167, 173, 175) THEN c.max_length ELSE c.precision END WHEN 'ISINDEXABLE' THEN c.max_length <> -1 AND c.system_type_id NOT IN (34, 35, 99, 241) WHEN 'USESANSITRIM' THEN CASE WHEN c.system_type_id IN (165, 167, 173, 175) AND c.max_length <> -1 THEN c.is_ansi_padded END WHEN 'ISIDNOTFORREPL' THEN 0 WHEN 'ISFULLTEXTINDEXED' THEN 0 WHEN 'FULLTEXTTYPECOLUMN' THEN 0 WHEN 'ISOUTPARAM' THEN 0 WHEN 'ISXMLINDEXABLE' THEN c.system_type_id = 241 WHEN 'STATISTICALSEMANTICS' THEN 0 WHEN 'ISCURSORTYPE' THEN 0 WHEN 'ISDETERMINISTIC' THEN CASE WHEN c.is_computed THEN (SELECT tsql_is_fixed(k.computed_definition) FROM __sys_columns k WHERE k.object_id = c.object_id AND k.column_id = c.column_id) END WHEN 'ISPRECISE' THEN CASE WHEN c.is_computed THEN c.system_type_id NOT IN (59, 62) END WHEN 'SYSTEMDATAACCESS' THEN CASE WHEN c.is_computed THEN 0 END WHEN 'USERDATAACCESS' THEN CASE WHEN c.is_computed THEN 0 END WHEN 'SCALE' THEN CASE WHEN c.system_type_id NOT IN (165, 167, 173, 175, 231, 239) THEN c.scale END WHEN 'ALLOWSNULL' THEN c.is_nullable WHEN 'ISIDENTITY' THEN c.is_identity WHEN 'ISCOMPUTED' THEN c.is_computed WHEN 'ISHIDDEN' THEN c.is_hidden WHEN 'ISROWGUIDCOL' THEN c.is_rowguidcol WHEN 'ISSPARSE' THEN c.is_sparse WHEN 'GENERATEDALWAYSTYPE' THEN c.generated_always_type WHEN 'CHARMAXLEN' THEN CASE WHEN c.system_type_id NOT IN (34, 35, 99, 165, 167, 173, 175, 231, 239, 241) THEN NULL WHEN c.max_length IN (-1, 0) THEN c.max_length WHEN c.system_type_id IN (231, 239) THEN c.max_length / 2 ELSE c.max_length END ELSE NULL END FROM {cols_src} c WHERE c.object_id = ({0}) AND c.name = ({1}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                    arg_sqls[0], arg_sqls[1], arg_sqls[2]
                ),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "FIRST_VALUE" if ignore_nulls => BoundExpr {
            sql: format!("tsql_first_non_null({})", arg_sqls.join(", ")),
            sql_type: arg_types.first().cloned().unwrap_or(SqlType::NVarChar(None)),
            nullable: true,
        },
        "LAST_VALUE" if ignore_nulls => BoundExpr {
            sql: format!("tsql_last_non_null({})", arg_sqls.join(", ")),
            sql_type: arg_types.first().cloned().unwrap_or(SqlType::NVarChar(None)),
            nullable: true,
        },
        "LAG" | "LEAD" | "FIRST_VALUE" | "LAST_VALUE" => BoundExpr {
            sql: format!("{fn_upper}({})", arg_sqls.join(", ")),
            sql_type: arg_types.first().cloned().unwrap_or(SqlType::NVarChar(None)),
            nullable: true,
        },
        "CEILING" | "FLOOR" | "ABS" | "ROUND" | "POWER" | "SIGN" => {
            let mut input = arg_types.first().cloned().unwrap_or(SqlType::Float);
            // Only these can overflow or fail to convert.
            let nullable = nullable_argument || matches!(fn_upper, "ABS" | "POWER") || !input.is_numeric();
            if input.is_string() || input == SqlType::Null {
                arg_sqls[0] = super::branch_sql(std::mem::take(&mut arg_sqls[0]), &input, &SqlType::Float);
                input = SqlType::Float;
            }
            let ty = match (&input, fn_upper) {
                (SqlType::TinyInt | SqlType::SmallInt, _) => SqlType::Int,
                (SqlType::Bit | SqlType::Real, _) => SqlType::Float,
                (SqlType::SmallMoney, _) => SqlType::Money,
                (SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale }, "SIGN") => {
                    // Both -1 and +1 require an integral digit.
                    let scale = (*scale).min(37);
                    input.with_decimal_shape((*precision).max(scale + 1), scale)
                }
                (SqlType::Decimal { precision, .. } | SqlType::Numeric { precision, .. }, "CEILING" | "FLOOR") =>
                    input.with_decimal_shape(*precision, 0),
                (SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. }, "POWER") =>
                    input.with_decimal_shape(38, *scale),
                (SqlType::Int | SqlType::BigInt | SqlType::Money, "POWER") => input.clone(),
                (_, "POWER") => SqlType::Float,
                _ => input.clone(),
            };
            if fn_upper == "ROUND" {
                if !(2..=3).contains(&arg_sqls.len()) {
                    return Err(SqlError::new(174, 15, 1, "ROUND requires 2 or 3 arguments."));
                }
                for (sql, ty) in arg_sqls.iter_mut().zip(&arg_types).skip(1) {
                    if !matches!(ty, SqlType::Int | SqlType::SmallInt | SqlType::TinyInt | SqlType::Null) {
                        *sql = format!("tsql_convert('INT', {sql}, 0, 0)");
                    }
                }
            }
            let args = arg_sqls.join(", ");
            let sql = match fn_upper {
                "CEILING" | "FLOOR" if input.is_integer() => args,
                "CEILING" if input.is_decimal() => format!("tsql_dec_ceil({args})"),
                "FLOOR" if input.is_decimal() => format!("tsql_dec_floor({args})"),
                "SIGN" => format!("tsql_sign({args})"),
                "ABS" if input == SqlType::BigInt => format!("tsql_abs_bigint({args})"),
                "ABS" if input.is_decimal() => format!("tsql_dec_abs({args})"),
                // The result is never a negative zero.
                "CEILING" if ty == SqlType::Float => format!("(CEIL({args}) + 0.0)"),
                "CEILING" => format!("CEIL({args})"),
                "ROUND" if matches!(ty, SqlType::Decimal { .. } | SqlType::Numeric { .. }) => {
                    let mode = if arg_sqls.len() == 2 { ", 0" } else { "" };
                    format!("tsql_round({args}{mode}, {})", ty.precision_and_scale().0)
                }
                "ROUND" => format!("tsql_round({args})"),
                "POWER" => format!("tsql_power({args})"),
                _ => format!("{fn_upper}({args})"),
            };
            let sql = if (fn_upper == "POWER" && ty != SqlType::Float)
                || (matches!(fn_upper, "ROUND" | "SIGN") && ty.is_decimal()) {
                let source = if fn_upper == "POWER" { conversion_source(&SqlType::Float, &ty) } else { String::new() };
                format!("tsql_convert('{}', {sql}, 0, 0{source})", ty.serialize_spec())
            } else {
                checked_integer(sql, &ty)
            };
            BoundExpr { sql, sql_type: ty, nullable }
        }
        "XACT_STATE" => {
            let idx = ctx.bind_xact_state()?;
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::SmallInt,
                nullable: true,
            }
        }
        "STRING_AGG" => {
            let order_clause = if let Some(ob) = within_group {
                let mut o_sqls = Vec::new();
                for o in ob {
                    let bo = lower_expr(&o.expr, ctx, scope)?;
                    let dir = if o.asc { "ASC" } else { "DESC" };
                    o_sqls.push(format!("{} {dir}", bo.ordered(projected_collation(&o.expr, ctx))));
                }
                format!(" ORDER BY {}", o_sqls.join(", "))
            } else {
                String::new()
            };
            if plain_arguments(args).nth(1).is_some_and(|e| !is_separator(e)) {
                return Err(SqlError::new(8733, 16, 1, "Separator parameter for STRING_AGG must be a string literal or variable."));
            }
            let separator = arg_types.get(1);
            let sql_type = match first_type {
                SqlType::VarChar(None) => SqlType::VarChar(None),
                SqlType::VarChar(_) | SqlType::Char(_) => SqlType::VarChar(Some(8000)),
                SqlType::NVarChar(None) => SqlType::NVarChar(None),
                _ => SqlType::NVarChar(Some(4000)),
            };
            if matches!(sql_type, SqlType::VarChar(_)) && matches!(separator, Some(SqlType::NVarChar(_) | SqlType::NChar(_))) {
                return Err(SqlError::new(8116, 16, 1, "Argument data type nvarchar is invalid for argument 2 of string_agg function."));
            }
            let joined = format!("GROUP_CONCAT({}{order_clause})", arg_sqls.join(", "));
            BoundExpr {
                sql: match sql_type {
                    SqlType::VarChar(None) | SqlType::NVarChar(None) => joined,
                    _ => format!("tsql_string_agg_limit({joined}, {})", i32::from(matches!(sql_type, SqlType::NVarChar(_)))),
                },
                sql_type,
                nullable: true,
            }
        }
        "GREATEST" | "LEAST" => {
            if ctx.vars.server_level() < 160 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    format!("'{fn_upper}' is not a recognized built-in function name."),
                ));
            }
            let sql_fn = if fn_upper == "GREATEST" {
                "tsql_typed_greatest"
            } else {
                "tsql_typed_least"
            };
            if arg_types.is_empty() {
                return Err(SqlError::new(174, 15, 1, format!("{fn_upper} requires at least one argument.")));
            }
            let fitted = super::fit_integer_literals(plain_arguments(args), &mut arg_types);
            let ret_ty = extrema_type(&arg_types)?;
            let mode = if ret_ty.is_string() {
                let coll = args.iter().find_map(|arg| match arg {
                    FunctionArg::Expr(e) => infer_expr_collation(e, ctx),
                    _ => None,
                });
                coll.as_deref().and_then(pockettsql_types::canonical_collation_name)
                    .unwrap_or_else(|| database_collation().name)
            } else if ret_ty == SqlType::UniqueIdentifier {
                "guid"
            } else if ret_ty.is_binary() {
                "binary"
            } else if ret_ty.is_decimal() {
                "decimal"
            } else if matches!(ret_ty, SqlType::DateTimeOffset(_)) {
                "DateTimeOffset_UTC"
            } else if ret_ty == SqlType::SqlVariant {
                "TSQL_VARIANT"
            } else if ret_ty.is_datetime() {
                "Latin1_General_BIN2"
            } else {
                "numeric"
            };
            let normalized = arg_sqls.into_iter().zip(&arg_types).map(|(sql, ty)| {
                if ret_ty == SqlType::UniqueIdentifier {
                    format!("tsql_guid_key({})", branch_sql(sql, ty, &ret_ty))
                } else {
                    branch_sql(sql, ty, &ret_ty)
                }
            }).collect::<Vec<_>>();
            let sql = format!("{sql_fn}('{mode}', {})", normalized.join(", "));
            BoundExpr {
                sql: if ret_ty == SqlType::UniqueIdentifier { format!("tsql_guid_value({sql})") } else { sql },
                sql_type: ret_ty,
                nullable: fitted || nullable_argument,
            }
        }
        "OBJECTPROPERTY" => {
            let id_e = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            let prop_e = arg_sqls.get(1).map(|s| s.as_str()).unwrap_or("''");
            BoundExpr {
                sql: super::object_names::object_property(ctx.conn, id_e, prop_e, false),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "OBJECTPROPERTYEX" => {
            let id_e = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            let prop_e = arg_sqls.get(1).map(|s| s.as_str()).unwrap_or("''");
            BoundExpr {
                sql: super::object_names::object_property(ctx.conn, id_e, prop_e, true),
                sql_type: SqlType::SqlVariant,
                nullable: true,
            }
        }
        "INDEXPROPERTY" => {
            let oid_e = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            let idx_e = arg_sqls.get(1).map(|s| s.as_str()).unwrap_or("''");
            let prop_e = arg_sqls.get(2).map(|s| s.as_str()).unwrap_or("''");
            BoundExpr {
                sql: format!(
                    "(SELECT CASE UPPER(TRIM(({prop_e}))) \
                      WHEN 'INDEXID' THEN i.index_id \
                      WHEN 'ISUNIQUE' THEN i.is_unique \
                      WHEN 'ISCLUSTERED' THEN COALESCE(i.is_clustered, i.is_primary_key) \
                      WHEN 'ISCOLUMNSTORE' THEN COALESCE(i.kind, 0) IN (5, 6) \
                      WHEN 'ISFULLTEXTKEY' THEN 0 \
                      WHEN 'ISDISABLED' THEN i.is_disabled \
                      ELSE NULL END \
                      FROM __sys_indexes i \
                      WHERE i.object_id = ({oid_e}) \
                        AND i.name = ({idx_e}) COLLATE SQL_Latin1_General_CP1_CI_AS \
                      LIMIT 1)"
                ),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "HOST_NAME" | "APP_NAME" | "PROGRAM_NAME" => BoundExpr {
            sql: if fn_upper == "HOST_NAME" { "tsql_host_name()" } else { "tsql_app_name()" }.into(),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "USER_NAME" => {
            if arg_sqls.is_empty() {
                let u_idx = ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
                BoundExpr {
                    sql: format!("?{u_idx}"),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: true,
                }
            } else {
                BoundExpr {
                    sql: format!(
                        "(SELECT name FROM __sys_principals WHERE principal_id = ({}) LIMIT 1)",
                        arg_sqls[0]
                    ),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: true,
                }
            }
        }
        "USER" | "CURRENT_USER" | "SESSION_USER" => {
            let u_idx = ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
            BoundExpr {
                sql: format!("?{u_idx}"),
                sql_type: SqlType::NVarChar(Some(128)),
                nullable: false,
            }
        }
        "IS_MEMBER" => {
            let role_expr = arg_sqls.first().map(|s| s.as_str()).unwrap_or("''");
            let cur_idx = ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
            BoundExpr {
                sql: format!(
                    "(CASE WHEN (({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS IN ('public', ?{cur_idx})) \
                     OR (lower(?{cur_idx}) IN ('dbo', 'sa') AND ({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS = 'db_owner') \
                     OR EXISTS(SELECT 1 FROM __sys_role_members rm \
                       JOIN __sys_principals r ON r.principal_id = rm.role_principal_id \
                       JOIN __sys_principals u ON u.principal_id = rm.member_principal_id \
                       WHERE u.name = ?{cur_idx} COLLATE SQL_Latin1_General_CP1_CI_AS \
                         AND r.name = ({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                     THEN 1 \
                     WHEN EXISTS(SELECT 1 FROM __sys_principals rp WHERE rp.type = 'R' \
                       AND rp.name = ({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS) THEN 0 END)"
                ),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "IS_ROLEMEMBER" => {
            let role_expr = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            let principal_expr = match arg_sqls.get(1) {
                Some(s) => format!("({s})"),
                None => {
                    let cur_idx =
                        ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
                    format!("?{cur_idx}")
                }
            };
            BoundExpr {
                sql: format!(
                    "(CASE \
                     WHEN ({role_expr}) IS NULL OR {principal_expr} IS NULL THEN NULL \
                     WHEN NOT EXISTS(SELECT 1 FROM __sys_principals rp WHERE rp.type = 'R' AND rp.name = ({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                       OR NOT EXISTS(SELECT 1 FROM __sys_principals up WHERE up.name = {principal_expr} COLLATE SQL_Latin1_General_CP1_CI_AS) THEN NULL \
                     WHEN (({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS = 'public') \
                       OR (lower({principal_expr}) IN ('dbo', 'sa') AND ({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS = 'db_owner') \
                       OR EXISTS(SELECT 1 FROM __sys_role_members rm \
                         JOIN __sys_principals r ON r.principal_id = rm.role_principal_id \
                         JOIN __sys_principals u ON u.principal_id = rm.member_principal_id \
                         WHERE u.name = {principal_expr} COLLATE SQL_Latin1_General_CP1_CI_AS \
                           AND r.name = ({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                     THEN 1 ELSE 0 END)"
                ),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "IS_SRVROLEMEMBER" => {
            let role_expr = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            let sql = if let Some(login_expr) = arg_sqls.get(1) {
                format!("tsql_is_srvrolemember({role_expr}, {login_expr}, 1)")
            } else {
                let cur_idx =
                    ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
                format!("tsql_is_srvrolemember({role_expr}, ?{cur_idx}, 0)")
            };
            BoundExpr {
                sql,
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "HAS_PERMS_BY_NAME" => {
            if !(3..=5).contains(&arg_sqls.len()) {
                return Err(SqlError::new(174, 15, 1, "HAS_PERMS_BY_NAME requires 3 to 5 arguments."));
            }
            let cur = ctx.vars.current_user().to_string();
            let sub_sec = arg_sqls.get(3).map(|s| s.as_str());
            let sub_cls = arg_sqls.get(4).map(|s| s.as_str());
            let inputs = arg_sqls
                .iter()
                .enumerate()
                .map(|(i, sql)| format!("({sql}) AS a{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            if cur.eq_ignore_ascii_case("dbo") || cur.eq_ignore_ascii_case("sa") {
                // Evaluate the supplied expressions even for the database owner.
                // Folding this call to 1 leaves dangling parameter bindings.
                let found = match args.first() {
                    Some(FunctionArg::Expr(name)) => super::object_names::object_id(name, None, ctx, scope)?.sql,
                    _ => "NULL".into(),
                };
                let sub_invalid = match (sub_sec, sub_cls) {
                    (Some(_), Some(_)) => {
                        "WHEN (a4 IS NOT NULL AND (UPPER(RTRIM(COALESCE(a1, ''))) <> 'OBJECT' OR UPPER(RTRIM(a4)) <> 'COLUMN' OR a3 IS NULL)) OR (a3 IS NOT NULL AND a4 IS NULL) THEN NULL".to_string()
                    }
                    (Some(_), None) => "WHEN a3 IS NOT NULL THEN NULL".to_string(),
                    _ => String::new(),
                };
                let sub_check = match (sub_sec, sub_cls) {
                    (Some(_), Some(_)) => {
                        let cols_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                            ctx.conn,
                            "__view_sys_all_columns",
                            None,
                        )?;
                        format!(
                            "WHEN a4 IS NOT NULL THEN EXISTS(SELECT 1 FROM {cols_src} __c WHERE __c.object_id = ({found}) AND __c.name = a3 COLLATE SQL_Latin1_General_CP1_CI_AS)"
                        )
                    }
                    _ => String::new(),
                };
                BoundExpr {
                    sql: format!(
                        "(WITH __perms AS MATERIALIZED (SELECT {inputs})
                        SELECT CASE
                            WHEN a2 IS NULL OR NOT tsql_valid_permission(a2) THEN NULL
                            {sub_invalid}
                            WHEN a0 IS NULL AND UPPER(RTRIM(COALESCE(a1, ''))) = 'SERVER' THEN
                                CASE
                                    WHEN tsql_is_server_perm(a2) = 1 OR UPPER(RTRIM(a2)) = 'ANY' THEN tsql_has_server_perm(a2)
                                    ELSE NULL
                                END
                            WHEN a0 IS NULL AND a1 IS NULL THEN
                                CASE
                                    WHEN tsql_is_server_perm(a2) = 1 THEN tsql_has_server_perm(a2)
                                    ELSE 1
                                END
                            WHEN UPPER(RTRIM(COALESCE(a1, ''))) = 'SERVER' OR a0 IS NULL OR a1 IS NULL THEN NULL
                            WHEN UPPER(RTRIM(a1)) <> 'OBJECT' THEN 1
                            WHEN tsql_parsename(a0, 1) IS NULL THEN NULL
                            WHEN substr(tsql_parsename(a0, 1), 1, 1) = '#' THEN tsql_temp_object_id(tsql_parsename(a0, 1)) IS NOT NULL
                            WHEN {found} IS NULL THEN 0
                            {sub_check}
                            ELSE 1
                        END FROM __perms)"
                    ),
                    sql_type: SqlType::Int,
                    nullable: true,
                }
            } else {
                let obj_lookup = match args.first() {
                    Some(FunctionArg::Expr(name)) => format!("COALESCE({}, 0)", super::object_names::object_id(name, None, ctx, scope)?.sql),
                    _ => "0".into(),
                };
                let cur_idx = ctx.push_param(SqlValue::String(cur));
                let sub_invalid = match (sub_sec, sub_cls) {
                    (Some(_), Some(_)) => {
                        "WHEN (a4 IS NOT NULL AND (UPPER(RTRIM(COALESCE(a1, ''))) <> 'OBJECT' OR UPPER(RTRIM(a4)) <> 'COLUMN' OR a3 IS NULL)) OR (a3 IS NOT NULL AND a4 IS NULL) THEN NULL".to_string()
                    }
                    (Some(_), None) => "WHEN a3 IS NOT NULL THEN NULL".to_string(),
                    _ => String::new(),
                };
                let sub_col_check = match (sub_sec, sub_cls) {
                    (Some(_), Some(_)) => {
                        let cols_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                            ctx.conn,
                            "__view_sys_all_columns",
                            None,
                        )?;
                        format!(
                            "WHEN a4 IS NOT NULL AND NOT EXISTS(SELECT 1 FROM {cols_src} __c WHERE __c.object_id = ({obj_lookup}) AND __c.name = a3 COLLATE SQL_Latin1_General_CP1_CI_AS) THEN 0"
                        )
                    }
                    _ => String::new(),
                };
                BoundExpr {
                    sql: format!(
                        "(WITH __perms AS MATERIALIZED (SELECT {inputs})
                        SELECT CASE
                            WHEN a2 IS NULL OR NOT tsql_valid_permission(a2) THEN NULL
                            {sub_invalid}
                            WHEN a0 IS NULL AND UPPER(RTRIM(COALESCE(a1, ''))) = 'SERVER' THEN
                                CASE
                                    WHEN tsql_is_server_perm(a2) = 1 OR UPPER(RTRIM(a2)) = 'ANY' THEN tsql_has_server_perm(a2)
                                    ELSE NULL
                                END
                            WHEN a0 IS NULL AND a1 IS NULL AND tsql_is_server_perm(a2) = 1 THEN tsql_has_server_perm(a2)
                            WHEN UPPER(RTRIM(COALESCE(a1, ''))) = 'SERVER' OR ((a0 IS NULL) <> (a1 IS NULL)) THEN NULL
                            {sub_col_check}
                            WHEN EXISTS(
                                SELECT 1 FROM __sys_permissions p
                                JOIN __sys_principals u ON (u.principal_id = p.grantee_principal_id OR u.principal_id IN (SELECT rm.member_principal_id FROM __sys_role_members rm WHERE rm.role_principal_id = p.grantee_principal_id))
                                WHERE u.name = ?{cur_idx} COLLATE SQL_Latin1_General_CP1_CI_AS
                                  AND p.permission_name COLLATE SQL_Latin1_General_CP1_CI_AS IN (a2, 'CONTROL')
                                  AND (p.class_desc = 'DATABASE' OR a0 IS NOT NULL AND (
                                       p.class_desc = 'OBJECT_OR_COLUMN' AND p.major_id = ({obj_lookup})
                                       OR p.class_desc = 'SCHEMA' AND p.major_id IN (
                                          SELECT schema_id FROM __sys_tables WHERE object_id = ({obj_lookup})
                                          UNION ALL SELECT schema_id FROM __sys_modules WHERE object_id = ({obj_lookup}))))
                                  AND p.state = 'G'
                            ) AND NOT EXISTS(
                                SELECT 1 FROM __sys_permissions p
                                JOIN __sys_principals u ON (u.principal_id = p.grantee_principal_id OR u.principal_id IN (SELECT rm.member_principal_id FROM __sys_role_members rm WHERE rm.role_principal_id = p.grantee_principal_id))
                                WHERE u.name = ?{cur_idx} COLLATE SQL_Latin1_General_CP1_CI_AS
                                  AND p.permission_name COLLATE SQL_Latin1_General_CP1_CI_AS IN (a2, 'CONTROL')
                                  AND (p.class_desc = 'DATABASE' OR a0 IS NOT NULL AND (
                                       p.class_desc = 'OBJECT_OR_COLUMN' AND p.major_id = ({obj_lookup})
                                       OR p.class_desc = 'SCHEMA' AND p.major_id IN (
                                          SELECT schema_id FROM __sys_tables WHERE object_id = ({obj_lookup})
                                          UNION ALL SELECT schema_id FROM __sys_modules WHERE object_id = ({obj_lookup}))))
                                  AND p.state = 'D'
                            ) THEN 1 ELSE 0
                        END FROM __perms)"
                    ),
                    sql_type: SqlType::Int,
                    nullable: true,
                }
            }
        }
        "SCHEMA_ID" => {
            if arg_sqls.is_empty() {
                let schema = ctx.push_param(SqlValue::String(ctx.vars.user_schema().0.to_owned()));
                BoundExpr {
                    sql: format!("(SELECT schema_id FROM __sys_schemas WHERE name = ?{schema} COLLATE SQL_Latin1_General_CP1_CI_AS)"),
                    sql_type: SqlType::Int,
                    nullable: true,
                }
            } else {
                BoundExpr {
                    sql: format!(
                        "(SELECT schema_id FROM __sys_schemas WHERE name = ({}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                        arg_sqls[0]
                    ),
                    sql_type: SqlType::Int,
                    nullable: true,
                }
            }
        }
        "SCHEMA_NAME" => {
            if arg_sqls.is_empty() {
                let (schema, exists) = ctx.vars.user_schema();
                let schema = if exists { SqlValue::String(schema.to_owned()) } else { SqlValue::Null };
                BoundExpr {
                    sql: format!("?{}", ctx.push_param(schema)),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: true,
                }
            } else {
                BoundExpr {
                    sql: format!(
                        "(SELECT name FROM __sys_schemas WHERE schema_id = ({}) LIMIT 1)",
                        arg_sqls[0]
                    ),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: true,
                }
            }
        }
        "SQL_VARIANT_PROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_variant_property({}, {})", pack_variant(ctx, &arg_types[0], &arg_sqls[0], false)?, arg_sqls[1]),
            sql_type: SqlType::SqlVariant,
            nullable: true,
        },
        "HASHBYTES" if arg_sqls.len() >= 2 => {
            let form = text_form(args.get(1), &arg_types[1], ctx);
            BoundExpr {
                sql: format!("tsql_hashbytes({}, {}, {form})", arg_sqls[0], arg_sqls[1]),
                sql_type: SqlType::VarBinary(Some(8000)),
                nullable: true,
            }
        }
        "COMPRESS" if !arg_sqls.is_empty() => {
            let form = text_form(args.first(), &arg_types[0], ctx);
            BoundExpr {
                sql: format!("tsql_compress({}, {form})", arg_sqls[0]),
                sql_type: SqlType::VarBinary(None),
                nullable: true,
            }
        }
        "VARP" | "VAR" | "STDEVP" | "STDEV" => {
            let sql_fn = format!("tsql_{}", fn_upper.to_ascii_lowercase());
            BoundExpr {
                sql: format!("{sql_fn}({distinct_prefix}{})", arg_sqls.join(", ")),
                sql_type: SqlType::Float,
                nullable: true,
            }
        }
        "SIN" | "COS" | "TAN" | "COT" | "ACOS" | "ASIN" | "ATAN" | "ATN2" => BoundExpr {
            sql: format!("tsql_{}({})", fn_upper.to_ascii_lowercase(), arg_sqls.join(", ")),
            sql_type: SqlType::Float,
            nullable: true,
        },
        "DEGREES" | "RADIANS" if arg_sqls.len() == 1 => {
            let sql_type = match &arg_types[0] {
                SqlType::TinyInt | SqlType::SmallInt | SqlType::Int => SqlType::Int,
                SqlType::BigInt => SqlType::BigInt,
                SqlType::Money | SqlType::SmallMoney => SqlType::Money,
                ty @ (SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. }) => ty.with_decimal_shape(38, (*scale).max(18)),
                _ => SqlType::Float,
            };
            BoundExpr {
                sql: format!("tsql_{}({}, '{}')", fn_upper.to_ascii_lowercase(), arg_sqls[0], sql_type.serialize_spec()),
                sql_type,
                nullable: true,
            }
        }
        // The functions came with SQL Server 2022, at any compatibility level.
        "LEFT_SHIFT" | "RIGHT_SHIFT" | "GET_BIT" | "SET_BIT" | "BIT_COUNT" if ctx.vars.server_level() < 160 =>
            return Err(SqlError::new(195, 15, 10, format!("'{fn_upper}' is not a recognized built-in function name."))),
        "LEFT_SHIFT" | "RIGHT_SHIFT" | "<<" | ">>" | "GET_BIT" | "SET_BIT" | "BIT_COUNT" => {
            let (function, sql_type, counts) = match fn_upper {
                "BIT_COUNT" => ("tsql_bit_count", SqlType::BigInt, 1..=1),
                "GET_BIT" => ("tsql_get_bit", SqlType::Bit, 2..=2),
                "SET_BIT" => ("tsql_set_bit", first_type.clone(), 2..=3),
                "LEFT_SHIFT" | "<<" => ("tsql_left_shift", first_type.clone(), 2..=2),
                _ => ("tsql_right_shift", first_type.clone(), 2..=2),
            };
            let (least, most) = (*counts.start(), *counts.end());
            if !counts.contains(&arg_sqls.len()) {
                let shown = fn_upper.to_ascii_lowercase();
                return Err(if least == most {
                    SqlError::new(174, 15, 1, format!("The {shown} function requires {least} argument(s)."))
                } else {
                    SqlError::new(189, 15, 1, format!("The {shown} function requires {least} to {most} arguments."))
                });
            }
            if fn_upper == "SET_BIT" && arg_sqls.len() == 2 { arg_sqls.push("1".into()); }
            BoundExpr {
                sql: format!("{function}({}, {})", arg_sqls.join(", "), argument_types::bit_width(&first_type)),
                sql_type,
                nullable: true,
            }
        }
        // A default binds it on its own.
        "NEWSEQUENTIALID" => return Err(SqlError::new(302, 16, 0,
            "The newsequentialid() built-in function can only be used in a DEFAULT expression for a column of type \
             'uniqueidentifier' in a CREATE TABLE or ALTER TABLE statement. It cannot be combined with other operators \
             to form a complex scalar expression.")),
        "APPROX_COUNT_DISTINCT" if matches!(first_type, SqlType::SqlVariant | SqlType::Xml) => {
            let mut error = super::invalid_operand(&first_type, "approx_count_distinct");
            error.state = if first_type == SqlType::Xml { 2 } else { 1 };
            return Err(error);
        }
        "APPROX_COUNT_DISTINCT" => BoundExpr {
            sql: format!("COUNT(DISTINCT {})", arg_sqls.join(", ")),
            sql_type: SqlType::BigInt,
            nullable: true,
        },
        "VECTOR_NORM" => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'VECTOR_NORM' is not a recognized built-in function name.",
                ));
            }
            let arg_list = if arg_sqls.len() == 1 {
                format!("{}, 'norm2'", arg_sqls[0])
            } else {
                arg_sqls.join(", ")
            };
            BoundExpr {
                sql: format!("tsql_vector_norm({arg_list})"),
                sql_type: SqlType::Float,
                nullable: true,
            }
        }
        "VECTOR_NORMALIZE" => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'VECTOR_NORMALIZE' is not a recognized built-in function name.",
                ));
            }
            let arg_list = if arg_sqls.len() == 1 {
                format!("{}, 'norm2'", arg_sqls[0])
            } else {
                arg_sqls.join(", ")
            };
            BoundExpr {
                sql: format!("tsql_vector_normalize({arg_list})"),
                sql_type: SqlType::NVarChar(None),
                nullable: true,
            }
        }
        _ => BoundExpr {
            // An unknown name appears in the error as written.
            sql: format!("{}({distinct_prefix}{})", name.table_name(), arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        }
    };

    Ok(base)
}

fn apply_over_clause(
    fn_upper: &str,
    w: &WindowSpec,
    base: &mut BoundExpr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<(), SqlError> {
    let resolved_w = if let Some(ref_name) = &w.window_ref {
        let base_w = ctx
            .window_defs
            .get(&ref_name.name_key())
            .cloned()
            .ok_or_else(|| {
                SqlError::new(
                    10751,
                    15,
                    1,
                    format!("The window name '{ref_name}' does not exist in the current scope."),
                )
            })?;
        let mut merged_pb = base_w.partition_by;
        if !w.partition_by.is_empty() {
            merged_pb = w.partition_by.clone();
        }
        let mut merged_ob = base_w.order_by;
        if !w.order_by.is_empty() {
            merged_ob.extend(w.order_by.clone());
        }
        let merged_frame = w.frame.clone().or(base_w.frame);
        pockettsql_parser::WindowSpec {
            window_ref: None,
            partition_by: merged_pb,
            order_by: merged_ob,
            frame: merged_frame,
        }
    } else {
        w.clone()
    };
    if let Some(state) = window_function_state(fn_upper) {
        if resolved_w.order_by.is_empty() {
            return Err(if w.window_ref.is_some() {
                SqlError::new(5366, 15, 3, format!(
                    "The function '{}' must have an OVER clause or a WINDOW with ORDER BY.", fn_upper.to_ascii_lowercase()))
            } else {
                SqlError::new(4112, 15, 1, format!("The function '{fn_upper}' must have an OVER clause with ORDER BY."))
            });
        }
        if resolved_w.frame.is_some() && !matches!(fn_upper, "FIRST_VALUE" | "LAST_VALUE") {
            return Err(SqlError::new(10752, 15, state, format!("The function '{fn_upper}' may not have a window frame.")));
        }
    }
    for o in &resolved_w.order_by {
        use crate::binder::grouping::{is_constant, is_integer_constant};
        let place = "Windowed functions, aggregates and NEXT VALUE FOR functions do not support";
        if is_integer_constant(&o.expr) {
            return Err(SqlError::new(5308, 16, 1, format!("{place} integer indices as ORDER BY clause expressions.")));
        }
        if is_constant(&o.expr) {
            return Err(SqlError::new(5309, 16, 1, format!("{place} constants as ORDER BY clause expressions.")));
        }
    }
    let mut over_parts = Vec::new();
    if !resolved_w.partition_by.is_empty() {
        let mut p_sqls = Vec::new();
        for p in &resolved_w.partition_by {
            p_sqls.push(lower_expr(p, ctx, scope)?.group_key("PARTITION BY")?.sql);
        }
        over_parts.push(format!("PARTITION BY {}", p_sqls.join(", ")));
    }
    if !resolved_w.order_by.is_empty() {
        let mut o_sqls = Vec::new();
        for o in &resolved_w.order_by {
            let bo = lower_expr(&o.expr, ctx, scope)?;
            super::check_sortable(&bo.sql_type)?;
            // Without this key SQLite does not have to read all rows before the first result.
            if crate::binder::grouping::gives_no_order(&o.expr) {
                continue;
            }
            let dir = if o.asc { "ASC" } else { "DESC" };
            o_sqls.push(format!("{} {dir}", bo.ordered(projected_collation(&o.expr, ctx))));
        }
        if !o_sqls.is_empty() {
            over_parts.push(format!("ORDER BY {}", o_sqls.join(", ")));
        }
    }
    if let Some(frame) = &resolved_w.frame {
        over_parts.push(frame.clone());
    }
    base.sql = format!("{} OVER ({})", base.sql, over_parts.join(" "));
    Ok(())
}

/// `geometry` and `geography` have no order.
fn check_spatial_argument(function: &str, position: usize, ty: &SqlType, distinct: bool) -> Result<(), SqlError> {
    let (name, operator) = (ty.sql_server_name(), function.to_ascii_lowercase());
    let invalid = |state| SqlError::new(8117, 16, state, format!("Operand data type {name} is invalid for {operator} operator."));
    match function {
        "MIN" | "MAX" => Err(SqlError::new(6210, 16, 1, format!("CLR type '{name}' is not fully comparable.")).followed_by(invalid(1))),
        "COUNT" | "COUNT_BIG" if distinct => Err(invalid(2)),
        "CHECKSUM" => Err(SqlError::new(8116, 16, 4, format!(
            "Argument data type sys.{name} is invalid for argument {} of checksum function.", position + 1))),
        _ => Ok(()),
    }
}

/// Few functions take text, ntext, image or xml.
fn check_large_argument(function: &str, position: usize, ty: &SqlType, text: bool, distinct: bool) -> Result<(), SqlError> {
    let xml = *ty == SqlType::Xml;
    let implicit = |target: &str| SqlError::new(257, 16, 3, format!(
        "Implicit conversion from data type xml to {target} is not allowed. Use the CONVERT function to run this query."));
    match function {
        "COUNT" | "COUNT_BIG" if distinct || !xml => Err(SqlError::new(8117, 16, if distinct { 2 } else { 1 },
            format!("Operand data type {} is invalid for {} operator.", ty.sql_server_name(), function.to_ascii_lowercase()))),
        "CONCAT" | "CONCAT_WS" | "CHARINDEX" if xml => Err(implicit("varchar")),
        "QUOTENAME" if xml => Err(implicit("nvarchar")),
        "CONCAT" | "CONCAT_WS" | "CHARINDEX" | "QUOTENAME" => Ok(()),
        "PATINDEX" if !xml => Ok(()),
        "BINARY_CHECKSUM" if xml => Ok(()),
        "CHECKSUM" | "BINARY_CHECKSUM" | "GREATEST" | "LEAST" => {
            let mut error = super::invalid_argument(ty, position, &function.to_ascii_lowercase());
            error.state = 4;
            Err(error)
        }
        "SUBSTRING" if xml && position == 0 => Err(super::invalid_argument(ty, position, "substring")),
        "HASHBYTES" => Err(super::invalid_argument(ty, position, "hashbytes")),
        "ISNUMERIC" if xml => Err(super::invalid_argument(ty, position, "isnumeric")),
        "TRIM" => Err(super::invalid_argument(ty, position, "Trim")),
        _ if text => Err(super::invalid_argument(ty, position, &function.to_ascii_lowercase())),
        _ => Ok(()),
    }
}

/// The result of a function that can change the length of its text. A result
/// of fixed length would get its trailing spaces back.
fn varying_text(input: Option<&SqlType>) -> SqlType {
    match input.map(SqlType::implicit_text_input) {
        Some(SqlType::Char(n)) => SqlType::VarChar(Some(n)),
        Some(SqlType::NChar(n)) => SqlType::NVarChar(Some(n)),
        None | Some(SqlType::Null) => SqlType::VarChar(Some(1)),
        Some(ty) => ty,
    }
}

// Argument positions that SQL Server converts to character data.
fn takes_text(function: &str, position: usize) -> bool {
    match function {
        "CONCAT" | "CONCAT_WS" => true,
        "REPLACE" | "TRANSLATE" => position < 3,
        "CHARINDEX" | "PATINDEX" | "DIFFERENCE" => position < 2,
        "STUFF" => matches!(position, 0 | 3),
        "LEN" | "UPPER" | "LOWER" | "LTRIM" | "RTRIM" | "TRIM" | "REVERSE" | "ASCII" | "UNICODE" | "SOUNDEX"
        | "QUOTENAME" | "PARSENAME" | "LEFT" | "RIGHT" | "REPLICATE" | "STRING_AGG" | "STRING_ESCAPE" => position == 0,
        _ => false,
    }
}

fn plain_arguments(args: &[FunctionArg]) -> impl Iterator<Item = &Expr> + Clone {
    args.iter().map(|arg| match arg {
        FunctionArg::Expr(e) => e,
        FunctionArg::Star => &Expr::Null,
    })
}

fn extrema_type(types: &[SqlType]) -> Result<SqlType, SqlError> {
    let mut ty = SqlType::Null;
    for next in types.iter().filter(|t| **t != SqlType::Null) {
        type_pair::check(Operation::Branch, &ty, next)?;
        ty = match (&ty, next) {
            (SqlType::Null, _) => next.clone(),
            (a,b) if a == b => a.clone(),
            (a,b) if a.is_binary() && b.is_binary() => {
                let size = a.max_length_bytes().max(b.max_length_bytes());
                SqlType::VarBinary(if a.max_length_bytes() < 0 || b.max_length_bytes() < 0 {
                    None
                } else { u16::try_from(size).ok() })
            }
            _ => widen_branch_type(ty, next),
        };
    }
    if ty == SqlType::Null { return Ok(SqlType::Int); }
    if ty.is_numeric() || ty.is_string() || ty.is_binary() || ty.is_datetime()
        || matches!(ty, SqlType::UniqueIdentifier | SqlType::SqlVariant)
    {
        return Ok(ty);
    }
    Err(SqlError::internal("Unsupported GREATEST or LEAST argument type."))
}

fn try_lower_simple_udf(fn_upper: &str, arg_sqls: &[String]) -> Option<BoundExpr> {
    // (tsql_name, min_args, is_fixed_sql, sql_or_udf_name, return_type, nullable)
    const SPECS: &[(&str, usize, bool, &str, SqlType, bool)] = &[
        ("GETDATE", 0, true, "tsql_getdate()", SqlType::DateTime, false),
        ("GETUTCDATE", 0, true, "tsql_getutcdate()", SqlType::DateTime, false),
        ("SYSDATETIME", 0, true, "tsql_sysdatetime()", SqlType::DateTime2(7), false),
        ("SYSUTCDATETIME", 0, true, "tsql_sysdatetime()", SqlType::DateTime2(7), false),
        ("SYSDATETIMEOFFSET", 0, true, "tsql_sysdatetimeoffset()", SqlType::DateTimeOffset(7), false),
        ("NEWID", 0, true, "tsql_newid()", SqlType::UniqueIdentifier, false),
        ("ORIGINAL_LOGIN", 0, true, "tsql_original_login()", SqlType::NVarChar(Some(128)), false),
        ("SUSER_ID", 0, false, "tsql_suser_id", SqlType::Int, true),
        ("SUSER_SID", 0, false, "tsql_suser_sid", SqlType::VarBinary(Some(85)), true),
        ("CONNECTIONPROPERTY", 0, false, "tsql_connectionproperty", SqlType::NVarChar(Some(128)), true),
        ("SESSIONPROPERTY", 0, false, "tsql_sessionproperty", SqlType::SqlVariant, true),
        ("FULLTEXTSERVICEPROPERTY", 0, false, "tsql_fulltextserviceproperty", SqlType::Int, true),
        ("CURRENT_REQUEST_ID", 0, true, "tsql_current_request_id()", SqlType::SmallInt, false),
        ("CURRENT_TRANSACTION_ID", 0, true, "tsql_current_transaction_id()", SqlType::BigInt, false),
        ("MIN_ACTIVE_ROWVERSION", 0, true, "(SELECT tsql_rowversion_bytes(COALESCE(val, 0) + 1) FROM __sys_rowversion_seq WHERE id = 1)", SqlType::VarBinary(Some(8)), false),
        ("SESSION_CONTEXT", 0, false, "tsql_session_context", SqlType::SqlVariant, true),
        ("CONTEXT_INFO", 0, true, "tsql_context_info()", SqlType::VarBinary(Some(128)), true),
        ("SQUARE", 0, false, "tsql_square", SqlType::Float, true),
        ("CRYPT_GEN_RANDOM", 1, false, "tsql_crypt_gen_random", SqlType::VarBinary(Some(8000)), true),
        ("ENCRYPTBYKEY", 2, false, "tsql_encryptbykey", SqlType::VarBinary(Some(8000)), true),
        ("DECRYPTBYKEY", 1, false, "tsql_decryptbykey", SqlType::VarBinary(Some(8000)), true),
        ("EVENTDATA", 0, true, "tsql_eventdata()", SqlType::Xml, true),
        ("TRIGGER_NESTLEVEL", 0, false, "tsql_trigger_nestlevel", SqlType::Int, true),
        ("CURSOR_STATUS", 0, false, "tsql_cursor_status", SqlType::SmallInt, false),
        ("RAND", 0, false, "tsql_rand", SqlType::Float, true),
        ("SID_BINARY", 0, false, "tsql_sid_binary", SqlType::VarBinary(Some(85)), true),
        ("PWDENCRYPT", 0, false, "tsql_pwdencrypt", SqlType::VarBinary(Some(128)), true),
        ("PWDCOMPARE", 0, false, "tsql_pwdcompare", SqlType::Int, false),
        ("QUOTENAME", 0, false, "tsql_quotename", SqlType::NVarChar(Some(258)), true),
        ("PARSENAME", 0, false, "tsql_parsename", SqlType::NVarChar(Some(128)), true),
        ("UNICODE", 0, false, "tsql_unicode", SqlType::Int, true),
        ("CHAR", 0, false, "tsql_char", SqlType::Char(1), true),
        ("NCHAR", 0, false, "tsql_nchar", SqlType::NChar(1), true),
        ("CHANGE_TRACKING_CURRENT_VERSION", 0, true, pockettsql_catalog::change_tracking::VISIBLE_VERSION, SqlType::BigInt, true),
        ("ENCRYPTBYPASSPHRASE", 2, false, "tsql_encryptbypassphrase", SqlType::VarBinary(Some(8000)), true),
        ("DECRYPTBYPASSPHRASE", 2, false, "tsql_decryptbypassphrase", SqlType::VarBinary(Some(8000)), true),
        ("SQRT", 0, false, "tsql_sqrt", SqlType::Float, true),
        ("LOG", 0, false, "tsql_log", SqlType::Float, true),
        ("LOG10", 0, false, "tsql_log10", SqlType::Float, true),
        ("EXP", 0, false, "tsql_exp", SqlType::Float, true),
        ("DATEFROMPARTS", 0, false, "tsql_datefromparts", SqlType::Date, true),
        ("DATETIMEFROMPARTS", 0, false, "tsql_datetimefromparts", SqlType::DateTime, true),
        ("SMALLDATETIMEFROMPARTS", 0, false, "tsql_smalldatetimefromparts", SqlType::SmallDateTime, true),
        ("ISDATE", 0, false, "tsql_isdate", SqlType::Int, true),
        ("ISNUMERIC", 0, false, "tsql_isnumeric", SqlType::Int, true),
        ("ISJSON", 0, false, "tsql_isjson", SqlType::Int, true),
        ("EOMONTH", 0, false, "tsql_eomonth", SqlType::Date, true),
        ("SERVERPROPERTY", 0, false, "tsql_serverproperty", SqlType::SqlVariant, true),
        ("DATABASEPROPERTY", 0, false, "tsql_databaseproperty", SqlType::Int, true),
        ("DATABASEPROPERTYEX", 0, false, "tsql_databasepropertyex", SqlType::SqlVariant, true),
        ("HOST_ID", 0, true, "tsql_host_id()", SqlType::Char(10), false),
        ("MAX_CONNECTIONS", 0, true, "32767", SqlType::Int, false),
        ("DECOMPRESS", 0, false, "tsql_decompress", SqlType::VarBinary(None), true),
        ("PI", 0, true, "tsql_pi()", SqlType::Float, false),
        ("JSON_CONTAINS", 0, false, "tsql_json_contains", SqlType::Bit, true),
    ];
    let (_, _, is_fixed, target, ty, nullable) = SPECS
        .iter()
        .find(|(n, min_a, _, _, _, _)| *n == fn_upper && arg_sqls.len() >= *min_a)?;
    let sql = if *is_fixed {
        (*target).to_string()
    } else {
        format!("{target}({})", arg_sqls.join(", "))
    };
    Some(BoundExpr {
        sql,
        sql_type: ty.clone(),
        nullable: *nullable,
    })
}

/// The id of the database principal with this name.
fn principal_id(name: &str) -> String {
    format!("COALESCE((SELECT principal_id FROM __sys_principals WHERE name = TRIM(({name})) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), CASE LOWER(TRIM(({name}))) WHEN 'dbo' THEN 1 WHEN 'guest' THEN 2 WHEN 'public' THEN 0 WHEN 'db_owner' THEN 16384 ELSE NULL END)")
}

fn lower_error_info_fn(fn_upper: &str, ctx: &mut BindContext<'_>) -> BoundExpr {
    let (ty, val) = match fn_upper {
        "ERROR_NUMBER" => (
            SqlType::Int,
            ctx.vars
                .last_catch_error()
                .map(|e| SqlValue::Int(e.number))
                .unwrap_or(SqlValue::Null),
        ),
        "ERROR_MESSAGE" => (
            SqlType::NVarChar(Some(4000)),
            ctx.vars
                .last_catch_error()
                .map(|e| SqlValue::String(e.message.clone()))
                .unwrap_or(SqlValue::Null),
        ),
        "ERROR_SEVERITY" => (
            SqlType::Int,
            ctx.vars
                .last_catch_error()
                .map(|e| SqlValue::Int(e.severity as i32))
                .unwrap_or(SqlValue::Null),
        ),
        "ERROR_STATE" => (
            SqlType::Int,
            ctx.vars
                .last_catch_error()
                .map(|e| SqlValue::Int(e.state as i32))
                .unwrap_or(SqlValue::Null),
        ),
        "ERROR_PROCEDURE" => (
            SqlType::NVarChar(Some(128)),
            ctx.vars
                .last_catch_procedure()
                .map(|p| SqlValue::String(p.to_string()))
                .unwrap_or(SqlValue::Null),
        ),
        _ => (
            SqlType::Int,
            ctx.vars
                .last_catch_error()
                .map(|e| SqlValue::Int(e.shown_line()))
                .unwrap_or(SqlValue::Null),
        ),
    };
    let idx = ctx.push_param(val);
    BoundExpr {
        sql: format!("?{idx}"),
        sql_type: ty,
        nullable: true,
    }
}

/// The error of a part that the function does not take for this type. The
/// server reports it for each row whose arguments are not NULL.
fn unsupported_datepart(function: &str, part: &str, ty: &SqlType) -> Option<(i32, u8, String)> {
    let time_part = matches!(part, "hour" | "minute" | "second" | "millisecond" | "microsecond" | "nanosecond");
    let fine_part = matches!(part, "microsecond" | "nanosecond");
    let zone = part == "tzoffset";
    let old = matches!(ty, SqlType::DateTime | SqlType::SmallDateTime) || !ty.is_datetime();
    let time = matches!(ty, SqlType::Time(_));
    let foreign = zone || match ty {
        SqlType::Date => time_part,
        SqlType::Time(_) => !time_part,
        _ => false,
    };
    let name = function.to_ascii_lowercase();
    let state = match function {
        "DATEDIFF" | "DATEDIFF_BIG" if zone || part == "iso_week" => {
            return Some((9806, if old { 2 } else { 1 }, format!("The datepart {part} is not supported by date function {name}.")));
        }
        "DATEADD" => match ty {
            SqlType::Date | SqlType::Time(_) if foreign => 1,
            SqlType::DateTime if zone || fine_part || part == "iso_week" => 0,
            SqlType::SmallDateTime if zone || fine_part || part == "iso_week" => 3,
            _ if zone || part == "iso_week" => 2,
            _ => return None,
        },
        "DATEPART" | "DATENAME" => {
            let named = function == "DATENAME";
            match ty {
                SqlType::Date if foreign => if named { 4 } else { 2 },
                SqlType::Time(_) if foreign => if named { 5 } else { 3 },
                _ if old && zone => {
                    let state = if named { 7 } else { 6 };
                    return Some((9810, state, format!("The datepart {part} is not supported by date function {name} for data type {}.", ty.sql_server_name())));
                }
                _ => return None,
            }
        }
        "DATETRUNC" => match ty {
            SqlType::Date | SqlType::Time(_) if foreign => 10,
            SqlType::SmallDateTime if zone || fine_part || matches!(part, "weekday" | "millisecond") => 8,
            SqlType::DateTime if zone || fine_part || part == "weekday" => 9,
            _ if zone || part == "nanosecond" || (part == "weekday" && !time) => 11,
            _ => return None,
        },
        _ => return None,
    };
    Some((9810, state, format!(
        "The datepart {part} is not supported by date function {name} for data type {}.", ty.sql_server_name())))
}

/// The argument of a date function. It reads text by the rule of `datetime`
/// (`legacy`) or of `datetimeoffset`.
fn date_text(sql: String, ty: &SqlType, legacy: bool) -> String {
    if ty.is_string() {
        format!("tsql_date_text({sql}, {})", i32::from(legacy))
    } else if ty.is_datetime() || *ty == SqlType::Null {
        sql
    } else {
        // Numbers and binary values are a datetime first.
        super::convert_sql(sql, ty, &SqlType::DateTime)
    }
}

fn lower_datepart_fn(
    fn_upper: &str,
    args: &[FunctionArg],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let part_str = pockettsql_parser::date_parts::date_part(&fn_upper.to_ascii_lowercase(), &args[0], ctx.vars.quoted_identifier())?;
    let part = pockettsql_parser::date_parts::canonical_datepart(&part_str);
    let part_idx = ctx.push_param(SqlValue::String(part_str));
    let mut lowered_args = vec![format!("?{part_idx}")];
    let mut arg_types = Vec::new();
    for arg in &args[1..] {
        match arg {
            FunctionArg::Expr(e) => {
                let mut b = lower_expr(e, ctx, scope)?;
                arg_types.push(b.sql_type.clone());
                if fn_upper == "DATETRUNC" && !(b.sql_type.is_string() || b.sql_type.is_datetime() || b.sql_type == SqlType::Null) {
                    return Err(super::invalid_argument(&b.sql_type, 1, "datetrunc"));
                }
                if fn_upper == "DATEADD" && arg_types.len() == 1 {
                    if !(b.sql_type.is_numeric() || b.sql_type == SqlType::Null) || b.sql_type == SqlType::Bit {
                        return Err(super::invalid_argument(&b.sql_type, 1, "dateadd"));
                    }
                } else {
                    b.sql_type.validate_assignment_pair(&SqlType::DateTime)?;
                }
                let count = fn_upper == "DATEADD" && arg_types.len() == 1;
                if !count && !(b.sql_type.is_string() || b.sql_type.is_datetime() || b.sql_type == SqlType::Null) {
                    b.sql = date_text(b.sql, &b.sql_type, false);
                    b.sql_type = SqlType::DateTime;
                }
                // Three digits only print a datetime. Its value is a tick.
                let exact = b.sql_type == SqlType::DateTime
                    && matches!(fn_upper, "DATEPART" | "DATENAME" | "DATEDIFF" | "DATEDIFF_BIG")
                    && matches!(part, Some("millisecond" | "microsecond" | "nanosecond"));
                lowered_args.push(if exact {
                    format!("tsql_datetime_instant({})", b.sql)
                } else if fn_upper == "DATEADD" && arg_types.len() == 1 {
                    b.sql
                } else {
                    date_text(b.sql, &b.sql_type, fn_upper == "DATEADD")
                });
            }
            FunctionArg::Star => lowered_args.push("*".into()),
        }
    }
    let input = match arg_types.last() {
        Some(ty) if ty.is_datetime() => ty.clone(),
        _ if fn_upper == "DATEADD" => SqlType::DateTime,
        _ => SqlType::DateTime2(7),
    };
    let refused = part.and_then(|part| match arg_types.last() {
        Some(ty) if part == "tzoffset" && matches!(fn_upper, "DATEPART" | "DATENAME")
            && !(ty.is_string() || ty.is_datetime() || *ty == SqlType::Null) => unsupported_datepart(fn_upper, part, ty),
        _ => unsupported_datepart(fn_upper, part, &input),
    });
    if fn_upper == "DATETRUNC" {
        let type_tag = match arg_types.last() {
            Some(SqlType::Date) => "date",
            Some(SqlType::SmallDateTime) => "smalldatetime",
            Some(SqlType::DateTime) => "datetime",
            Some(SqlType::DateTimeOffset(_)) => "datetimeoffset",
            _ => "datetime2",
        };
        let type_tag = match arg_types.last() {
            Some(SqlType::Time(scale)) => format!("time:{scale}"),
            _ => type_tag.to_string(),
        };
        let tag_idx = ctx.push_param(SqlValue::String(type_tag));
        lowered_args.push(format!("?{tag_idx}"));
    }
    let sql_fn = match fn_upper {
        "DATEADD" => "tsql_dateadd",
        "DATEDIFF" => "tsql_datediff",
        "DATEDIFF_BIG" => "tsql_datediff_big",
        "DATETRUNC" => "tsql_datetrunc",
        "DATENAME" => "tsql_datename",
        _ => "tsql_datepart",
    };
    let ty = match fn_upper {
        "DATETRUNC" => match arg_types.last() {
            Some(
                dt_ty @ (SqlType::Date
                | SqlType::Time(_)
                | SqlType::SmallDateTime
                | SqlType::DateTime
                | SqlType::DateTime2(_)
                | SqlType::DateTimeOffset(_)),
            ) => dt_ty.clone(),
            _ => SqlType::DateTime2(7),
        },
        "DATEADD" => {
            let ty = arg_types.last().filter(|ty| ty.is_datetime()).cloned().unwrap_or(SqlType::DateTime);
            if let (Some(count), Some(source)) = (lowered_args.get_mut(1), arg_types.first())
                && !matches!(source, SqlType::TinyInt | SqlType::SmallInt | SqlType::Int)
            {
                // SQL Server 2025 also accepts a bigint count.
                let target = if ctx.vars.compat_level() >= 170 { "BIGINT" } else { "INT" };
                let hint = super::conversion_source(source, &SqlType::BigInt);
                *count = format!("tsql_convert('{target}', {count}, 0, 0{hint})");
            }
            lowered_args.push(format!("'{}'", ty.serialize_spec()));
            ty
        }
        "DATEDIFF_BIG" => SqlType::BigInt,
        "DATENAME" => SqlType::NVarChar(Some(30)),
        _ => SqlType::Int,
    };
    Ok(BoundExpr {
        sql: match refused {
            Some((number, state, message)) => format!("tsql_datepart_error({number}, {state}, '{message}', {})", lowered_args.join(", ")),
            None => format!("{sql_fn}({})", lowered_args.join(", ")),
        },
        sql_type: ty,
        nullable: true,
    })
}

fn lower_percentile_fn(
    fn_upper: &str,
    arg_sqls: &[String],
    within_group: Option<&[OrderByExpr]>,
    over: Option<&WindowSpec>,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let wg = within_group.ok_or_else(|| {
        SqlError::invalid_syntax(format!("{fn_upper} requires a WITHIN GROUP (ORDER BY ...) clause."))
    })?;
    let first_ob = wg.first().ok_or_else(|| {
        SqlError::invalid_syntax(format!("{fn_upper} requires ORDER BY expression."))
    })?;
    let p_sql = arg_sqls.first().ok_or_else(|| {
        SqlError::invalid_syntax(format!("{fn_upper} requires a percentile argument."))
    })?;
    let val_be = lower_expr(&first_ob.expr, ctx, scope)?;
    let is_desc = i32::from(!first_ob.asc);
    let is_cont = i32::from(fn_upper.ends_with("_CONT"));
    let agg_expr = format!("json_group_array({})", val_be.sql);
    let over_clause = if let Some(w) = over {
        let resolved_w = if let Some(ref_name) = &w.window_ref {
            ctx.window_defs
                .get(&ref_name.name_key())
                .cloned()
                .unwrap_or_else(|| w.clone())
        } else {
            w.clone()
        };
        let mut parts = Vec::new();
        if !resolved_w.partition_by.is_empty() {
            let mut ps = Vec::new();
            for p in &resolved_w.partition_by {
                ps.push(lower_expr(p, ctx, scope)?.group_key("PARTITION BY")?.sql);
            }
            parts.push(format!("PARTITION BY {}", ps.join(", ")));
        }
        format!(" OVER ({})", parts.join(" "))
    } else {
        String::new()
    };
    let ret_ty = if is_cont != 0 {
        SqlType::Float
    } else {
        val_be.sql_type
    };
    Ok(BoundExpr {
        sql: format!("tsql_percentile_eval({agg_expr}{over_clause}, {p_sql}, {is_desc}, {is_cont})"),
        sql_type: ret_ty,
        nullable: true,
    })
}
