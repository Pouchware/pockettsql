//! CHANGETABLE and the functions of change tracking.
use super::*;
use super::from::TvfColSpec;
use pockettsql_catalog::change_tracking::{VISIBLE_VERSION, is_tracked, key_columns};
use pockettsql_catalog::schema::ColumnCatalogMeta;

/// The parser gives the name of the table as one argument.
fn tracked_table(target: &Expr, ctx: &mut BindContext<'_>) -> Result<TableMeta, SqlError> {
    let Expr::String { value, .. } = target else {
        return Err(SqlError::internal("Missing table of CHANGETABLE."));
    };
    let name = pockettsql_parser::parse_object_name(value)?;
    let shown = name.display();
    let schema = name.schema_name().unwrap_or(ctx.default_schema).to_owned();
    let Some(meta) = ctx.find_table_cached(&schema, name.table_name())? else {
        if ctx.find_named_module(&name, None)?.is_some() {
            return Err(SqlError::new(22107, 16, 1, format!(
                "Object '{shown}' is of a data type that is not supported by the CHANGETABLE function. The object must be a user-defined table.")));
        }
        return Err(SqlError::invalid_object(&shown));
    };
    if !is_tracked(ctx.conn, meta.object_id)? {
        return Err(SqlError::new(22105, 16, 1, format!("Change tracking is not enabled on table '{shown}'.")));
    }
    Ok(meta)
}

fn key_collation(column: &ColumnCatalogMeta) -> Option<&'static str> {
    let own = column.collation_name.as_deref().and_then(pockettsql_types::collation::canonical_collation_name);
    if column.sql_type.is_string() { own.or_else(|| Some(pockettsql_types::collation::database_collation().name)) } else { None }
}

/// The key of a stored change, and the same value for a comparison.
fn stored_key(at: usize, column: &ColumnCatalogMeta) -> (String, String) {
    let value = format!("tsql_apply_unpack(json_extract(l.pk_json, '$[{at}]'))");
    let compared = match (&column.sql_type, key_collation(column)) {
        (SqlType::VarBinary(_), _) => format!("tsql_bin_key({value})"),
        (_, Some(name)) => format!("{value} COLLATE {}", sqlite_ident(pockettsql_types::collation::comparison_name(name, &column.sql_type))),
        _ => crate::expr::BoundExpr { sql: value.clone(), sql_type: column.sql_type.clone(), nullable: false }.with_key_collation().sql,
    };
    (value, compared)
}

fn key_specs(keys: &[&ColumnCatalogMeta]) -> Vec<TvfColSpec> {
    keys.iter().map(|c| (c.name.clone(), c.sql_type.clone(), false)).collect()
}

/// The keys compare like in the table. The operation is a code of the server.
pub(super) fn record_collations(
    target: &Expr, cols: &[TvfColSpec], qual: &str, ctx: &mut BindContext<'_>,
) -> Result<(), SqlError> {
    let meta = tracked_table(target, ctx)?;
    let names: Vec<String> = cols.iter().map(|c| c.0.clone()).collect();
    let values: Vec<ProjectionSemantics> = names.iter().map(|name| ProjectionSemantics {
        collation: if name == "SYS_CHANGE_OPERATION" {
            Some("Latin1_General_BIN2")
        } else {
            meta.columns.iter().find(|c| c.name == *name).and_then(key_collation)
        },
        ..Default::default()
    }).collect();
    ctx.record_projection(qual, &names, &values);
    Ok(())
}

/// CHANGETABLE(CHANGES table, version).
pub(super) fn lower_changes(
    args: &[Expr], ctx: &mut BindContext<'_>, outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<TvfColSpec>), SqlError> {
    let meta = tracked_table(&args[0], ctx)?;
    let since = format!("IFNULL({}, 0)", lower_expr(&args[1], ctx, outer_scope)?.sql);
    let keys = key_columns(ctx.conn, &meta)?;
    let (values, compared): (Vec<_>, Vec<_>) = keys.iter().enumerate().map(|(at, c)| stored_key(at, c)).unzip();
    let partition = compared.join(", ");
    let inner = values.iter().enumerate().map(|(i, v)| format!(", {v} AS k{i}")).collect::<String>();
    let groups = compared.iter().enumerate().map(|(i, v)| format!(", {v} AS g{i}")).collect::<String>();
    let shown = keys.iter().enumerate()
        .map(|(i, c)| {
            // The value comes from JSON, so it has no collation of its own.
            let collate = key_collation(c).map(|name| format!(" COLLATE {}",
                sqlite_ident(pockettsql_types::collation::comparison_name(name, &c.sql_type)))).unwrap_or_default();
            format!(", MAX(CASE WHEN h.first = 1 THEN h.k{i} END){collate} AS {}", sqlite_ident(&c.name))
        }).collect::<String>();
    let sql = format!(
        "SELECT MAX(h.v) AS SYS_CHANGE_VERSION, MAX(CASE WHEN h.o = 'I' THEN h.v END) AS SYS_CHANGE_CREATION_VERSION,
                CASE WHEN MAX(CASE WHEN h.last = 1 THEN h.o END) = 'D' THEN 'D'
                     WHEN MAX(CASE WHEN h.first = 1 THEN h.o END) = 'I' THEN 'I' ELSE 'U' END AS SYS_CHANGE_OPERATION,
                CASE WHEN COUNT(h.m) = COUNT(*) THEN tsql_ct_mask(group_concat(h.m ORDER BY h.first)) END AS SYS_CHANGE_COLUMNS,
                MAX(CASE WHEN h.last = 1 THEN h.x END) AS SYS_CHANGE_CONTEXT{shown}
         FROM (SELECT l.change_version AS v, l.operation AS o, l.changed_cols AS m, l.context AS x{inner}{groups},
                      ROW_NUMBER() OVER (PARTITION BY {partition} ORDER BY l.change_seq) AS first,
                      ROW_NUMBER() OVER (PARTITION BY {partition} ORDER BY l.change_seq DESC) AS last
               FROM __sys_ct_changes l
               WHERE l.object_id = {} AND {since} >= 0 AND l.change_version > {since} AND l.change_version <= {VISIBLE_VERSION}) h
         GROUP BY {}", meta.object_id, (0..keys.len()).map(|i| format!("h.g{i}")).collect::<Vec<_>>().join(", "));
    let mut cols: Vec<TvfColSpec> = vec![
        ("SYS_CHANGE_VERSION".into(), SqlType::BigInt, true), ("SYS_CHANGE_CREATION_VERSION".into(), SqlType::BigInt, true),
        ("SYS_CHANGE_OPERATION".into(), SqlType::NChar(1), true), ("SYS_CHANGE_COLUMNS".into(), SqlType::VarBinary(Some(4100)), true),
        ("SYS_CHANGE_CONTEXT".into(), SqlType::VarBinary(Some(128)), true),
    ];
    cols.extend(key_specs(&keys));
    Ok((sql, cols))
}

/// CHANGETABLE(VERSION table, (columns), (values)). The columns are texts
/// before the values.
pub(super) fn lower_version(
    args: &[Expr], ctx: &mut BindContext<'_>, outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<TvfColSpec>), SqlError> {
    let meta = tracked_table(&args[0], ctx)?;
    let (names, values) = args[1..].split_at((args.len() - 1) / 2);
    let keys = key_columns(ctx.conn, &meta)?;
    let refused = |number, text: String| SqlError::new(number, 16, 1, text);
    if names.len() != keys.len() {
        return Err(refused(22110, format!(
            "The number of columns specified in the CHANGETABLE(VERSION ...) function does not match the number of primary key columns for table '{}'.",
            meta.table_name)));
    }
    let base = "__ct_row";
    let mut scope: Vec<ScopeColumn> = keys.iter().map(|c| ScopeColumn {
        qualifier: Some(base.into()), display_name: c.name.clone(), physical_name: c.name.clone(), sql_type: c.sql_type.clone(),
        nullable: false, is_identity: false, hidden: false, rowguid: false, computed_sql: None,
    }).collect();
    scope.extend_from_slice(outer_scope);
    let mut terms = Vec::with_capacity(keys.len());
    for (name, value) in names.iter().zip(values) {
        let Expr::String { value: name, .. } = name else { return Err(SqlError::internal("Missing column of CHANGETABLE.")) };
        let column = keys.iter().find(|c| c.name.same_name(name)).ok_or_else(|| refused(22111, format!(
            "The column '{name}' specified in the CHANGETABLE(VERSION ...) function is not part of the primary key for table '{}'.",
            meta.table_name)))?;
        if matches!(value, Expr::Null)
            && matches!(column.sql_type, SqlType::Date | SqlType::Time(_) | SqlType::DateTime2(_) | SqlType::DateTimeOffset(_))
        {
            let clash = SqlError::new(206, 16, 2, format!(
                "Operand type clash: {} is incompatible with int", column.sql_type.sql_server_name()));
            return Err(clash.clone().followed_by(clash));
        }
        let equal = Expr::BinaryOp {
            op: BinaryOp::Eq, left: Box::new(Expr::CompoundIdent(vec![base.into(), column.name.clone()])), right: Box::new(value.clone()),
        };
        terms.push(format!("({})", lower_expr(&equal, ctx, &scope)?.sql));
    }
    let row = sqlite_ident(base);
    let same = keys.iter().enumerate().map(|(at, c)| {
        let (_, stored) = stored_key(at, c);
        let own = format!("{row}.{}", sqlite_ident(&c.name));
        let own = if matches!(c.sql_type, SqlType::VarBinary(_)) { format!("tsql_bin_key({own})") } else { own };
        format!(" AND {stored} = {own}")
    }).collect::<String>();
    let last = |field: &str| format!(
        "(SELECT l.{field} FROM __sys_ct_changes l WHERE l.object_id = {} AND l.change_version <= {VISIBLE_VERSION}{same}
          ORDER BY l.change_seq DESC LIMIT 1)", meta.object_id);
    let shown = keys.iter().map(|c| format!(", {row}.{0} AS {0}", sqlite_ident(&c.name))).collect::<String>();
    let sql = format!("SELECT {} AS SYS_CHANGE_VERSION, {} AS SYS_CHANGE_CONTEXT{shown} FROM {} AS {row} WHERE {}",
        last("change_version"), last("context"), sqlite_table_ref(&meta.physical_name), terms.join(" AND "));
    let mut cols: Vec<TvfColSpec> = vec![
        ("SYS_CHANGE_VERSION".into(), SqlType::BigInt, true), ("SYS_CHANGE_CONTEXT".into(), SqlType::VarBinary(Some(128)), true),
    ];
    cols.extend(key_specs(&keys));
    Ok((sql, cols))
}
