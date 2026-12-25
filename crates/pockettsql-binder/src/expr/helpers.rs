use pockettsql_types::collation::Name;
use super::*;

pub(super) fn is_known_type_method(up: &str) -> bool {
    matches!(
        up,
        "VALUE"
            | "QUERY"
            | "EXIST"
            | "TOSTRING"
            | "GETLEVEL"
            | "GETANCESTOR"
            | "ISDESCENDANTOF"
            | "GETDESCENDANT"
            | "GETREPARENTEDVALUE"
            | "STDISTANCE"
            | "STLENGTH"
            | "STAREA"
            | "STCONTAINS"
            | "STINTERSECTS"
            | "STWITHIN"
            | "STBUFFER"
            | "STCENTROID"
            | "STENVELOPE"
            | "STDIMENSION"
            | "STGEOMETRYTYPE"
            | "STISEMPTY"
            | "STISVALID"
            | "STSRID"
            | "STX"
            | "STY"
            | "LAT"
            | "LONG"
            | "STNUMPOINTS"
            | "STPOINTN"
            | "STASTEXT"
            | "STASBINARY"
    )
}

pub(super) fn parse_type_str(s: &str) -> SqlType {
    if let Some(ty) = SqlType::deserialize_spec(s) {
        return ty;
    }
    if let Ok(batch) = pockettsql_parser::parse_batch(&format!("DECLARE @__t {s}"))
        && let Some(Stmt::Declare(decls)) = batch.statements.first()
        && let Some(d) = decls.first()
    {
        return d.sql_type.clone();
    }
    SqlType::NVarChar(Some(4000))
}

/// The name that errors of XQuery show for a column.
fn xml_method_name(target: &Expr, method: &str, scope: &[ScopeColumn]) -> String {
    let method = method.to_ascii_lowercase();
    match target {
        Expr::CompoundIdent(parts) => format!("{}.{method}()", parts.join(".")),
        Expr::Ident(name) => match scope.iter().find(|c| c.display_name.same_name(name)).and_then(|c| c.qualifier.as_ref()) {
            Some(table) => format!("{table}.{name}.{method}()"),
            None => format!("{name}.{method}()"),
        },
        _ => format!("{method}()"),
    }
}

/// The value on which a method works. Only here a column of nodes() has a use.
pub(crate) fn lower_method_target(target: &Expr, ctx: &mut BindContext<'_>, scope: &[ScopeColumn]) -> Result<BoundExpr, SqlError> {
    let outer = std::mem::replace(&mut ctx.takes_nodes, matches!(target, Expr::Ident(_) | Expr::CompoundIdent(_)));
    let result = lower_expr(target, ctx, scope);
    ctx.takes_nodes = outer;
    result
}

/// The arguments of an XML function: the text of the query, and the values
/// that it takes from variables and columns.
pub(crate) fn lower_xquery(
    target: &Expr, method: &str, query: Option<&Expr>, ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<(String, String), SqlError> {
    let Some(Expr::String { value: text, .. }) = query else {
        return Err(SqlError::new(8172, 16, 1, format!(
            "The argument 1 of the XML data type method \"{}\" must be a string literal.", method.to_ascii_lowercase())));
    };
    let place = xml_method_name(target, method, scope);
    let (mut out, mut values, mut count, mut rest) = (String::new(), String::new(), 0, text.as_str());
    while let Some(at) = rest.find("sql:") {
        let (before, after) = rest.split_at(at);
        out.push_str(before);
        let call = ["sql:variable", "sql:column"].into_iter().find_map(|name| {
            let inner = after.strip_prefix(name)?.trim_start().strip_prefix('(')?.trim_start();
            let quote = inner.chars().next().filter(|c| matches!(c, '"' | '\''))?;
            let (name_text, end) = inner[1..].split_once(quote)?;
            Some((name, name_text, end.trim_start().strip_prefix(')')?))
        });
        let Some((kind, name, after)) = call else {
            out.push_str("sql:");
            rest = &after[4..];
            continue;
        };
        let value = if kind == "sql:variable" {
            Expr::Var(name.trim_start_matches('@').to_owned())
        } else {
            let parts = name.split('.').map(|part| part.trim_matches(['[', ']']).to_owned()).collect::<Vec<_>>();
            if parts.len() == 1 { Expr::Ident(name.trim_matches(['[', ']']).to_owned()) } else { Expr::CompoundIdent(parts) }
        };
        let value = lower_expr(&value, ctx, scope)?;
        let kind = match &value.sql_type {
            SqlType::Bit => "b",
            ty if ty.is_numeric() => "n",
            _ => "s",
        };
        let sql = if kind == "b" { value.sql } else {
            format!("tsql_convert('{}', {}, 126, 0, '{}')", SqlType::NVarChar(None).serialize_spec(), value.sql, value.sql_type.serialize_spec())
        };
        values.push_str(&format!(", '{kind}', {sql}"));
        out.push_str(&format!("sql:variable({count})"));
        count += 1;
        rest = after;
    }
    out.push_str(rest);
    pockettsql_catalog::xml::check_query(&out, method.eq_ignore_ascii_case("value")).map_err(|e| {
        let mut error = SqlError::from_storage_function(&e).unwrap_or_else(|| SqlError::internal(e));
        if error.number != 40510 {
            error.message = format!("XQuery [{place}]: {}", error.message.trim_start_matches("XQuery: "));
        }
        error
    })?;
    Ok((format!("?{}", ctx.push_param(SqlValue::String(out))), values))
}

fn lower_xml_method(
    target: &Expr, target_sql: &str, method: &str, args: &[Expr], ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let (query, values) = lower_xquery(target, method, args.first(), ctx, scope)?;
    let method = method.to_ascii_lowercase();
    if method != "value" {
        return Ok(BoundExpr {
            sql: format!("tsql_xml_{method}({target_sql}, {query}{values})"),
            sql_type: if method == "query" { SqlType::Xml } else { SqlType::Bit },
            nullable: true,
        });
    }
    let Some(Expr::String { value: ty, .. }) = args.get(1) else {
        return Err(SqlError::new(8172, 16, 2, "The argument 2 of the XML data type method \"value\" must be a string literal."));
    };
    let sql_type = parse_type_str(ty);
    let spec = ctx.push_param(SqlValue::String(sql_type.serialize_spec()));
    let kind = ctx.push_param(SqlValue::String(ty.clone()));
    Ok(BoundExpr {
        sql: format!("tsql_convert(?{spec}, tsql_xml_value({target_sql}, {query}, ?{kind}{values}), 0, 0)"),
        sql_type,
        nullable: true,
    })
}

pub(super) fn lower_method_call(
    target: &Expr,
    target_be: BoundExpr,
    method: &str,
    args: &[Expr],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let m_up = method.to_ascii_uppercase();
    if target_be.sql_type == SqlType::Xml && matches!(m_up.as_str(), "VALUE" | "QUERY" | "EXIST") {
        return lower_xml_method(target, &target_be.sql, method, args, ctx, scope);
    }
    let mut arg_be = Vec::with_capacity(args.len());
    for a in args {
        arg_be.push(lower_expr(a, ctx, scope)?);
    }
    if target_be.sql_type == SqlType::HierarchyId {
        node_arguments(method, &mut arg_be)?;
    }

    match m_up.as_str() {
        "TOSTRING" => {
            let (fn_name, length) = if matches!(target_be.sql_type, SqlType::Geometry | SqlType::Geography) {
                ("tsql_spatial_as_text", None)
            } else {
                ("tsql_hid_to_string", Some(4000))
            };
            Ok(BoundExpr {
                sql: format!("{fn_name}({})", target_be.sql),
                sql_type: SqlType::NVarChar(length),
                nullable: true,
            })
        }
        "STDISTANCE" if !arg_be.is_empty() => {
            let is_geog = i32::from(matches!(target_be.sql_type, SqlType::Geography));
            Ok(BoundExpr {
                sql: format!(
                    "tsql_spatial_distance({}, {}, {is_geog})",
                    target_be.sql, arg_be[0].sql
                ),
                sql_type: SqlType::Float,
                nullable: true,
            })
        }
        "STLENGTH" => {
            let is_geog = i32::from(matches!(target_be.sql_type, SqlType::Geography));
            Ok(BoundExpr {
                sql: format!("tsql_spatial_length({}, {is_geog})", target_be.sql),
                sql_type: SqlType::Float,
                nullable: true,
            })
        }
        "STAREA" => {
            let is_geog = i32::from(matches!(target_be.sql_type, SqlType::Geography));
            Ok(BoundExpr {
                sql: format!("tsql_spatial_area({}, {is_geog})", target_be.sql),
                sql_type: SqlType::Float,
                nullable: true,
            })
        }
        "STCONTAINS" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_contains({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: true,
        }),
        "STINTERSECTS" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_intersects({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: true,
        }),
        "STWITHIN" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_within({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: true,
        }),
        "STBUFFER" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_buffer({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STCENTROID" => Ok(BoundExpr {
            sql: format!("tsql_spatial_centroid({})", target_be.sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STENVELOPE" => Ok(BoundExpr {
            sql: format!("tsql_spatial_envelope({})", target_be.sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STDIMENSION" => Ok(BoundExpr {
            sql: format!("tsql_spatial_dimension({})", target_be.sql),
            sql_type: SqlType::Int,
            nullable: true,
        }),
        "STGEOMETRYTYPE" => Ok(BoundExpr {
            sql: format!("tsql_spatial_type({})", target_be.sql),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        }),
        "STISEMPTY" => Ok(BoundExpr {
            sql: format!("tsql_spatial_is_empty({})", target_be.sql),
            sql_type: SqlType::Bit,
            nullable: true,
        }),
        "STISVALID" => Ok(BoundExpr {
            sql: format!("tsql_spatial_is_valid({})", target_be.sql),
            sql_type: SqlType::Bit,
            nullable: true,
        }),
        "STSRID" => {
            let def_srid = if matches!(target_be.sql_type, SqlType::Geography) {
                4326
            } else {
                0
            };
            Ok(BoundExpr {
                sql: format!("tsql_spatial_srid({}, {def_srid})", target_be.sql),
                sql_type: SqlType::Int,
                nullable: true,
            })
        }
        "STX" | "LONG" => Ok(BoundExpr {
            sql: format!("tsql_spatial_x({})", target_be.sql),
            sql_type: SqlType::Float,
            nullable: true,
        }),
        "STY" | "LAT" => Ok(BoundExpr {
            sql: format!("tsql_spatial_y({})", target_be.sql),
            sql_type: SqlType::Float,
            nullable: true,
        }),
        "STNUMPOINTS" => Ok(BoundExpr {
            sql: format!("tsql_spatial_num_points({})", target_be.sql),
            sql_type: SqlType::Int,
            nullable: true,
        }),
        "STPOINTN" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_point_n({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STASTEXT" => Ok(BoundExpr {
            sql: format!("tsql_spatial_as_text({})", target_be.sql),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        }),
        "STASBINARY" => Ok(BoundExpr {
            sql: format!("tsql_spatial_as_binary({})", target_be.sql),
            sql_type: SqlType::VarBinary(None),
            nullable: true,
        }),
        "STINTERSECTION" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_intersection({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STUNION" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_union({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STDIFFERENCE" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_difference({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STSYMDIFFERENCE" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_symdifference({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STEQUALS" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_equals({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: target_be.nullable || arg_be[0].nullable,
        }),
        "STDISJOINT" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_disjoint({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: target_be.nullable || arg_be[0].nullable,
        }),
        "STTOUCHES" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_touches({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: target_be.nullable || arg_be[0].nullable,
        }),
        "STCROSSES" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_crosses({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: target_be.nullable || arg_be[0].nullable,
        }),
        "STOVERLAPS" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_overlaps({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: target_be.nullable || arg_be[0].nullable,
        }),
        "STNUMGEOMETRIES" => Ok(BoundExpr {
            sql: format!("tsql_spatial_num_geometries({})", target_be.sql),
            sql_type: SqlType::Int,
            nullable: true,
        }),
        "STGEOMETRYN" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_spatial_geometry_n({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STSTARTPOINT" => Ok(BoundExpr {
            sql: format!("tsql_spatial_start_point({})", target_be.sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STENDPOINT" => Ok(BoundExpr {
            sql: format!("tsql_spatial_end_point({})", target_be.sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "STISCLOSED" => Ok(BoundExpr {
            sql: format!("tsql_spatial_is_closed({})", target_be.sql),
            sql_type: SqlType::Bit,
            nullable: true,
        }),
        "STISSIMPLE" => Ok(BoundExpr {
            sql: format!("tsql_spatial_is_simple({})", target_be.sql),
            sql_type: SqlType::Bit,
            nullable: true,
        }),
        "STEXTERIORRING" => Ok(BoundExpr {
            sql: format!("tsql_spatial_exterior_ring({})", target_be.sql),
            sql_type: target_be.sql_type.clone(),
            nullable: true,
        }),
        "GETLEVEL" => Ok(BoundExpr {
            sql: format!("tsql_hid_get_level({})", target_be.sql),
            sql_type: SqlType::SmallInt,
            nullable: target_be.nullable,
        }),
        "GETANCESTOR" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_hid_get_ancestor({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::HierarchyId,
            nullable: true,
        }),
        "ISDESCENDANTOF" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_hid_is_descendant_of({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: target_be.nullable || arg_be[0].nullable,
        }),
        "GETDESCENDANT" if arg_be.len() >= 2 => Ok(BoundExpr {
            sql: format!(
                "tsql_hid_get_descendant({}, {}, {})",
                target_be.sql, arg_be[0].sql, arg_be[1].sql
            ),
            sql_type: SqlType::HierarchyId,
            nullable: true,
        }),
        "GETREPARENTEDVALUE" if arg_be.len() >= 2 => Ok(BoundExpr {
            sql: format!(
                "tsql_hid_get_reparented({}, {}, {})",
                target_be.sql, arg_be[0].sql, arg_be[1].sql
            ),
            sql_type: SqlType::HierarchyId,
            nullable: true,
        }),
        _ => Err(SqlError::invalid_syntax(format!("Unknown method '.{method}'."))),
    }
}

/// Check a method of `hierarchyid` and give its arguments their types.
/// A node has methods only.
pub(super) fn check_property(ty: &SqlType, name: &str) -> Result<(), SqlError> {
    if *ty != SqlType::HierarchyId {
        return Ok(());
    }
    Err(SqlError::new(6592, 16, 3, format!(
        "Could not find property or field '{name}' for type 'Microsoft.SqlServer.Types.SqlHierarchyId' in assembly 'Microsoft.SqlServer.Types'.")))
}

fn node_arguments(method: &str, args: &mut [BoundExpr]) -> Result<(), SqlError> {
    // The names of methods are case-sensitive.
    let types: &[SqlType] = match method {
        "ToString" | "GetLevel" => &[],
        "GetAncestor" => &[SqlType::Int],
        "IsDescendantOf" => &[SqlType::HierarchyId],
        "GetDescendant" | "GetReparentedValue" => &[SqlType::HierarchyId, SqlType::HierarchyId],
        _ => return Err(SqlError::new(6506, 16, 10, format!(
            "Could not find method '{method}' for type 'Microsoft.SqlServer.Types.SqlHierarchyId' in assembly 'Microsoft.SqlServer.Types'"))),
    };
    if args.len() != types.len() {
        return Err(SqlError::new(174, 15, 1, format!("The {method} function requires {} argument(s).", types.len())));
    }
    for (arg, ty) in args.iter_mut().zip(types) {
        if arg.sql_type != *ty && arg.sql_type != SqlType::Null {
            arg.sql_type.validate_assignment_pair(ty)?;
            arg.sql = convert_sql(std::mem::take(&mut arg.sql), &arg.sql_type, ty);
            arg.sql_type = ty.clone();
        }
    }
    Ok(())
}

const SPATIAL_METHODS: &[&str] = &[
    "STGeomFromText", "STPointFromText", "STLineFromText", "STPolyFromText", "STMPointFromText", "STMLineFromText",
    "STMPolyFromText", "STGeomCollFromText", "STGeomFromWKB", "STPointFromWKB", "STLineFromWKB", "STPolyFromWKB",
    "STMPointFromWKB", "STMLineFromWKB", "STMPolyFromWKB", "STGeomCollFromWKB", "GeomFromGml", "Parse", "Point",
    "UnionAggregate", "EnvelopeAggregate", "CollectionAggregate", "ConvexHullAggregate",
];

pub(super) fn lower_static_method_call(
    type_name: &str,
    method: &str,
    args: &[Expr],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let t_up = type_name.to_ascii_uppercase();
    let m_up = method.to_ascii_uppercase();
    let class = match t_up.as_str() {
        "GEOMETRY" => Some(("SqlGeometry", SqlType::Geometry)),
        "GEOGRAPHY" => Some(("SqlGeography", SqlType::Geography)),
        "HIERARCHYID" => Some(("SqlHierarchyId", SqlType::HierarchyId)),
        _ => None,
    };
    if let Some((class, ty)) = class {
        if method == "Null" {
            return Ok(BoundExpr { sql: "NULL".into(), sql_type: ty, nullable: true });
        }
        let known: &[&str] = if class == "SqlHierarchyId" { &["GetRoot", "Parse"] } else { SPATIAL_METHODS };
        // The names of methods are case-sensitive.
        if !known.contains(&method) {
            return Err(SqlError::new(6506, 16, 10, format!(
                "Could not find method '{method}' for type 'Microsoft.SqlServer.Types.{class}' in assembly 'Microsoft.SqlServer.Types'")));
        }
    }
    let mut arg_be = Vec::with_capacity(args.len());
    for a in args {
        arg_be.push(lower_expr(a, ctx, scope)?);
    }
    if t_up == "HIERARCHYID" {
        let count = usize::from(method == "Parse");
        if arg_be.len() != count {
            return Err(SqlError::new(174, 15, 1, format!("The {method} function requires {count} argument(s).")));
        }
    }

    match (t_up.as_str(), m_up.as_str()) {
        ("HIERARCHYID", "GETROOT") => Ok(BoundExpr {
            sql: "tsql_hid_root()".into(),
            sql_type: SqlType::HierarchyId,
            nullable: false,
        }),
        ("HIERARCHYID", "PARSE") if !arg_be.is_empty() => Ok(BoundExpr {
            sql: convert_sql(arg_be[0].sql.clone(), &arg_be[0].sql_type.implicit_text_input(), &SqlType::HierarchyId),
            sql_type: SqlType::HierarchyId,
            nullable: arg_be[0].nullable,
        }),
        (
            "GEOMETRY",
            "STGEOMFROMTEXT" | "PARSE" | "STPOINTFROMTEXT" | "STLINEFROMTEXT" | "STPOLYFROMTEXT"
            | "STMPOINTFROMTEXT" | "STMLINEFROMTEXT" | "STMPOLYFROMTEXT" | "STGEOMCOLLFROMTEXT",
        ) if !arg_be.is_empty() => {
            let srid_sql = arg_be.get(1).map(|x| x.sql.as_str()).unwrap_or("0");
            Ok(BoundExpr {
                sql: format!("tsql_geom_from_text({}, {srid_sql})", arg_be[0].sql),
                sql_type: SqlType::Geometry,
                nullable: arg_be[0].nullable,
            })
        }
        (
            "GEOGRAPHY",
            "STGEOMFROMTEXT" | "PARSE" | "STPOINTFROMTEXT" | "STLINEFROMTEXT" | "STPOLYFROMTEXT"
            | "STMPOINTFROMTEXT" | "STMLINEFROMTEXT" | "STMPOLYFROMTEXT" | "STGEOMCOLLFROMTEXT",
        ) if !arg_be.is_empty() => {
            let srid_sql = arg_be.get(1).map(|x| x.sql.as_str()).unwrap_or("4326");
            Ok(BoundExpr {
                sql: format!("tsql_geog_from_text({}, {srid_sql})", arg_be[0].sql),
                sql_type: SqlType::Geography,
                nullable: arg_be[0].nullable,
            })
        }
        ("GEOMETRY", "POINT") if arg_be.len() >= 3 => Ok(BoundExpr {
            sql: format!(
                "tsql_geom_point({}, {}, {})",
                arg_be[0].sql, arg_be[1].sql, arg_be[2].sql
            ),
            sql_type: SqlType::Geometry,
            nullable: false,
        }),
        ("GEOGRAPHY", "POINT") if arg_be.len() >= 3 => Ok(BoundExpr {
            sql: format!(
                "tsql_geog_point({}, {}, {})",
                arg_be[0].sql, arg_be[1].sql, arg_be[2].sql
            ),
            sql_type: SqlType::Geography,
            nullable: false,
        }),
        _ => Err(SqlError::invalid_syntax(format!("Unsupported static method '{type_name}::{method}'."))),
    }
}

pub(super) fn lower_fulltext_predicate(
    fn_upper: &str,
    args: &[FunctionArg],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    if args.len() < 2 {
        return Err(SqlError::invalid_syntax(format!("{fn_upper} requires (column_or_star, search_condition).")));
    }
    let search_be = match &args[1] {
        FunctionArg::Expr(e) => lower_expr(e, ctx, scope)?,
        _ => return Err(SqlError::invalid_syntax("Invalid search condition.")),
    };

    // Determine qualifier and column filter
    let (qual_opt, col_filter_prefix) = match &args[0] {
        FunctionArg::Star => (None, None),
        FunctionArg::Expr(Expr::Ident(c)) => (None, Some(c.clone())),
        FunctionArg::Expr(Expr::CompoundIdent(parts)) if parts.len() >= 2 => {
            let q = parts[parts.len() - 2].clone();
            let c = parts[parts.len() - 1].clone();
            (Some(q), Some(c))
        }
        FunctionArg::Expr(Expr::String { value, .. }) if value.starts_with("__COLS__:") => {
            let cols_space = value["__COLS__:".len()..].replace(',', " ");
            (None, Some(format!("{{{cols_space}}}")))
        }
        _ => (None, None),
    };

    let matched_alias = if let Some(q) = &qual_opt {
        ctx.table_aliases
            .iter()
            .find(|(a, _)| a.same_name(q))
            .cloned()
    } else if let Some(Expr::Ident(col)) = match &args[0] {
        FunctionArg::Expr(e) => Some(e),
        _ => None,
    } {
        ctx.table_aliases
            .iter()
            .find(|(_, m)| m.columns.iter().any(|c| c.name.same_name(col)))
            .cloned()
            .or_else(|| ctx.table_aliases.first().cloned())
    } else {
        ctx.table_aliases.first().cloned()
    };

    if let Some((alias_name, tmeta)) = matched_alias {
        let Some(ft_meta) = find_fulltext_index(ctx.conn, tmeta.object_id)? else {
            let state = if matches!(args[0], FunctionArg::Star) { 4 } else { 2 };
            return Err(SqlError::new(7601, 16, state, format!(
                "Cannot use a CONTAINS or FREETEXT predicate on table or indexed view '{}.{}' because it is not full-text indexed.",
                tmeta.schema_name, tmeta.table_name)));
        };
        let match_udf = if fn_upper == "FREETEXT" {
            "tsql_freetext_match_expr"
        } else {
            "tsql_fts_match_expr"
        };
        let match_expr = match col_filter_prefix {
            Some(cf) => {
                let p_idx = ctx.push_param(SqlValue::String(format!("{cf} : (")));
                format!("(?{p_idx} || {match_udf}({}) || ')')", search_be.sql)
            }
            None => format!("{match_udf}({})", search_be.sql),
        };
        let fts_ident = sqlite_ident(&ft_meta.fts_table_name);
        let key = tmeta.storage_rowid()?;
        let rowid_ref = if ctx.table_aliases.len() > 1 || qual_opt.is_some() {
            format!("{}.{key}", sqlite_ident(&alias_name))
        } else {
            key.to_string()
        };
        return Ok(BoundExpr {
            sql: format!(
                "({rowid_ref} IN (SELECT rowid FROM {fts_ident} WHERE {fts_ident} MATCH {match_expr}))"
            ),
            sql_type: SqlType::Bit,
            nullable: false,
        });
    }

    // Scalar fallback
    if let FunctionArg::Expr(e) = &args[0] {
        let col_be = lower_expr(e, ctx, scope)?;
        return Ok(BoundExpr {
            sql: format!("tsql_fts_eval({}, {})", col_be.sql, search_be.sql),
            sql_type: SqlType::Bit,
            nullable: false,
        });
    }

    Err(SqlError::new(
        7601,
        16,
        2,
        "Cannot use a CONTAINS or FREETEXT predicate because the table is not full-text indexed.",
    ))
}

/// Every value takes the declared type of its variable.
pub(super) fn extract_scalar_udf_return(
    stmts: &[Stmt], subst: &mut Arguments, types: &mut HashMap<String, SqlType>,
) -> Option<Expr> {
    let typed = |value: Expr, ty: &SqlType| Expr::Cast { expr: Box::new(value), sql_type: ty.clone(), is_try: false };
    for s in stmts {
        match s {
            Stmt::BeginEnd(inner) => {
                if let Some(e) = extract_scalar_udf_return(inner, subst, types) {
                    return Some(e);
                }
            }
            Stmt::Declare(decls) => {
                for d in decls {
                    if d.table_type.is_some() {
                        return None;
                    }
                    let e = d
                        .init
                        .as_ref()
                        .map(|ie| subst_expr(ie, subst))
                        .unwrap_or(Expr::Null);
                    types.insert(d.name.name_key(), d.sql_type.clone());
                    subst.insert(&d.name, typed(e, &d.sql_type));
                }
            }
            Stmt::SetVar {
                name,
                value,
            } => {
                let e = typed(subst_expr(value, subst), types.get(&name.name_key())?);
                subst.insert(name, e);
            }
            Stmt::Return(Some(e)) => {
                let s = subst_expr(e, subst);
                if expr_contains_procid(&s) {
                    return None;
                }
                return Some(s);
            }
            _ => return None,
        }
    }
    None
}

/// Whether a function body can evaluate the argument more than once.
pub(super) fn is_repeatable(expr: &Expr) -> bool {
    match expr {
        Expr::Null | Expr::Int(_) | Expr::Float(_) | Expr::Money(_) | Expr::Bool(_) | Expr::Binary(_)
        | Expr::String { .. } | Expr::Var(_) | Expr::Ident(_) | Expr::CompoundIdent(_) => true,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::Collate { expr, .. } => is_repeatable(expr),
        Expr::BinaryOp { left, right, .. } => is_repeatable(left) && is_repeatable(right),
        Expr::FunctionCall { name, args, over: None, .. } => name.schema_name().is_none()
            && !["NEWID", "NEWSEQUENTIALID", "RAND", "CRYPT_GEN_RANDOM"].iter().any(|f| name.table_name().eq_ignore_ascii_case(f))
            && args.iter().all(|arg| matches!(arg, FunctionArg::Expr(e) if is_repeatable(e))),
        _ => false,
    }
}

pub(super) fn expr_contains_procid(expr: &Expr) -> bool {
    match expr {
        Expr::SysVar(n) => n.eq_ignore_ascii_case("PROCID"),
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. } => expr_contains_procid(expr),
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_contains_procid(left) || expr_contains_procid(right)
        }
        Expr::FunctionCall { args, .. } => args.iter().any(|a| match a {
            FunctionArg::Expr(e) => expr_contains_procid(e),
            FunctionArg::Star => false,
        }),
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_some_and(expr_contains_procid)
                || when_clauses
                    .iter()
                    .any(|(c, r)| expr_contains_procid(c) || expr_contains_procid(r))
                || else_clause.as_deref().is_some_and(expr_contains_procid)
        }
        Expr::InList { expr, list, .. } => {
            expr_contains_procid(expr) || list.iter().any(expr_contains_procid)
        }
        Expr::Between {
            expr, low, high, ..
        } => expr_contains_procid(expr) || expr_contains_procid(low) || expr_contains_procid(high),
        _ => false,
    }
}

/// The table of a column that is written without one.
pub(crate) fn table_of_column(column: &str, scope: &[ScopeColumn], ctx: &BindContext<'_>) -> Option<String> {
    resolve_scope_col(None, column, scope, ctx).ok()?.qualifier
}

/// The columns of the query itself. The columns of the queries around it follow.
pub(super) fn own_columns<'a>(scope: &'a [ScopeColumn], ctx: &BindContext<'_>) -> &'a [ScopeColumn] {
    scope.strip_suffix(ctx.outer_scope.as_slice()).unwrap_or(scope)
}

/// How many queries lie between this one and the one with the column.
pub(super) fn level_of_column(parts: &[&str], scope: &[ScopeColumn], ctx: &BindContext<'_>) -> Option<usize> {
    let (name, tables) = parts.split_last()?;
    let own = own_columns(scope, ctx).len();
    let mut rest = scope;
    std::iter::once(own).chain(ctx.outer_widths.iter().rev().copied()).position(|width| {
        let (level, others) = rest.split_at(width.min(rest.len()));
        rest = others;
        level.iter().any(|c| match tables.last() {
            Some(table) => c.qualifier.as_deref().is_some_and(|own| own.same_name(table)),
            None => c.answers_to(name),
        })
    })
}

pub(super) fn resolve_scope_col(
    qual: Option<&str>,
    name: &str,
    scope: &[ScopeColumn],
    ctx: &BindContext<'_>,
) -> Result<ScopeColumn, SqlError> {
    // The flattened column storage is nearest first. Search each lexical
    // level separately so shadowing and ambiguity stop at the right depth.
    let mut remaining = scope;
    let inherited = if scope.ends_with(&ctx.outer_scope) { ctx.outer_scope.len() } else { 0 };
    let widths = std::iter::once(scope.len() - inherited)
        .chain(ctx.outer_widths.iter().rev().copied())
        .chain(std::iter::once(usize::MAX));
    let accepts = |c: &ScopeColumn| c.is_pseudocolumn(name) || c.display_name.same_name(name)
        && pockettsql_types::collation::database_accepts(&c.display_name, name);
    for (depth, width) in widths.enumerate() {
        let resolved = |c: &ScopeColumn| {
            if ctx.outer_widths.len().checked_sub(depth).is_some_and(|level| ctx.limit_levels.contains(&level)) {
                return Err(SqlError::new(4115, 15, 1, format!(
                    "The reference to column \"{name}\" is not allowed in an argument to a TOP, OFFSET, or FETCH clause. Only references to columns at an outer scope or standalone expressions and subqueries are allowed here."
                )));
            }
            if depth > 0 {
                let level = ctx.outer_widths.len().checked_sub(depth);
                if let Some(error) = ctx.ungrouped.iter().filter(|u| Some(u.level) == level).find_map(|u| u.error(c)) {
                    return Err(error);
                }
            }
            Ok(c.clone())
        };
        let (level, rest) = remaining.split_at(width.min(remaining.len()));
        remaining = rest;
        if let Some(q) = qual {
            let mut found = false;
            for c in level {
                if c.qualifier.as_deref().is_some_and(|cq| cq.same_name(q)) {
                    found = true;
                    if accepts(c) {
                        return resolved(c);
                    }
                }
            }
            if found {
                return Err(SqlError::invalid_column(name));
            }
        } else {
            let mut matches = level.iter().filter(|c| accepts(c));
            if let Some(first) = matches.next() {
                let q = first.qualifier.as_deref().unwrap_or("");
                if matches.any(|c| !c.qualifier.as_deref().unwrap_or("").same_name(q)) {
                    return Err(SqlError::new(209, 16, 1, format!("Ambiguous column name '{name}'.")));
                }
                return resolved(first);
            }
        }
        if remaining.is_empty() { break; }
    }
    if let Some(q) = qual {
        return Err(SqlError::new(4104, 16, 1,
            format!("The multi-part identifier \"{q}.{name}\" could not be bound.")));
    }
    Err(SqlError::invalid_column(name))
}

pub(crate) fn widen_branch_type(cur: SqlType, next: &SqlType) -> SqlType {
    widen_result_type(cur, next, false)
}

pub(crate) fn widen_set_type(cur: SqlType, next: &SqlType) -> SqlType {
    widen_result_type(cur, next, true)
}

/// The type of a string that also holds the characters of a binary value.
fn text_wide_enough(ty: &SqlType, bytes: Option<u16>) -> SqlType {
    match ty {
        SqlType::Char(n) | SqlType::VarChar(Some(n)) => SqlType::VarChar(bytes.map(|b| b.max(*n))),
        SqlType::NChar(n) | SqlType::NVarChar(Some(n)) => SqlType::NVarChar(bytes.map(|b| b.div_ceil(2).max(*n))),
        ty => ty.clone(),
    }
}

/// The bytes that a text of fixed length holds.
fn fixed_width(ty: &SqlType) -> Option<u16> {
    match ty {
        SqlType::Char(n) => Some(*n),
        SqlType::NChar(n) => n.checked_mul(2),
        _ => None,
    }
}

fn widen_result_type(cur: SqlType, next: &SqlType, set_operation: bool) -> SqlType {
    if cur == SqlType::Null {
        return next.clone();
    }
    if *next == SqlType::Null || cur == *next {
        return cur;
    }
    if cur == SqlType::SqlVariant || *next == SqlType::SqlVariant {
        return SqlType::SqlVariant;
    }
    if (cur == SqlType::UniqueIdentifier && next.is_string()) || (cur.is_string() && *next == SqlType::UniqueIdentifier) {
        return SqlType::UniqueIdentifier;
    }
    if let Some(ty) = [&cur, next].into_iter().find(|ty| ty.is_clr()) {
        return ty.clone();
    }
    // A bit takes the precision of a decimal, even when 1 does not fit.
    match (&cur, next) {
        (SqlType::Bit, ty @ (SqlType::Decimal { .. } | SqlType::Numeric { .. }))
        | (ty @ (SqlType::Decimal { .. } | SqlType::Numeric { .. }), SqlType::Bit) => return ty.clone(),
        _ => {}
    }
    if (cur == SqlType::Xml && next.is_string()) || (cur.is_string() && *next == SqlType::Xml) {
        return SqlType::Xml;
    }
    // A binary value has the lowest precedence.
    let binary = |ty: &SqlType| match ty {
        SqlType::Binary(n) => Some(Some(*n)),
        SqlType::VarBinary(n) => Some(*n),
        _ => None,
    };
    match (binary(&cur), binary(next)) {
        // Two values of fixed length give one if the binary value fits.
        (Some(Some(width)), None) if matches!(cur, SqlType::Binary(_)) && fixed_width(next).is_some_and(|n| n >= width) => return next.clone(),
        (None, Some(Some(width))) if matches!(next, SqlType::Binary(_)) && fixed_width(&cur).is_some_and(|n| n >= width) => return cur,
        (Some(a), Some(b)) if matches!(cur, SqlType::VarBinary(_)) || matches!(next, SqlType::VarBinary(_)) =>
            return SqlType::VarBinary(a.zip(b).map(|(a, b)| a.max(b))),
        (Some(width), None) => return text_wide_enough(next, width),
        (None, Some(width)) => return text_wide_enough(&cur, width),
        _ => {}
    }
    if let Some(ty) = cur.common_temporal(next) {
        return ty;
    }
    if (cur.is_string() || cur.is_numeric()) && matches!(next, SqlType::DateTime | SqlType::SmallDateTime)
        || cur.is_string() && next.is_numeric()
    {
        return next.clone();
    }
    if cur.is_string() && next.is_string() {
        // The large types come before all others, and NTEXT before TEXT.
        if let Some(ty) = [SqlType::NText, SqlType::Text].into_iter().find(|ty| cur == *ty || next == ty) {
            return ty;
        }
        let width = |ty: &SqlType| match ty {
            SqlType::VarChar(n) | SqlType::NVarChar(n) => *n,
            SqlType::Char(n) | SqlType::NChar(n) => Some(*n),
            _ => None,
        };
        let width = width(&cur).zip(width(next)).map(|(a, b)| a.max(b));
        return match (&cur, next) {
            (SqlType::NVarChar(_), _) | (_, SqlType::NVarChar(_))
            | (SqlType::NChar(_), SqlType::VarChar(_)) | (SqlType::VarChar(_), SqlType::NChar(_)) =>
                SqlType::NVarChar(width.map(|n| n.min(4000))),
            (SqlType::NChar(_), _) | (_, SqlType::NChar(_)) =>
                width.map_or(SqlType::NVarChar(None), |n| SqlType::NChar(n.min(4000))),
            (SqlType::Char(a), SqlType::Char(b)) => SqlType::Char(*a.max(b)),
            _ => SqlType::VarChar(width),
        };
    }
    if (cur.is_numeric() || cur.is_decimal()) && (next.is_numeric() || next.is_decimal()) {
        if matches!(cur, SqlType::Float) || matches!(next, SqlType::Float) {
            return SqlType::Float;
        }
        if matches!(cur, SqlType::Real) || matches!(next, SqlType::Real) {
            return SqlType::Real;
        }
        if matches!(cur, SqlType::Decimal { .. } | SqlType::Numeric { .. }) || matches!(next, SqlType::Decimal { .. } | SqlType::Numeric { .. }) {
            let (p1, s1) = cur.precision_and_scale();
            let (p2, s2) = next.precision_and_scale();
            let integral = (p1 - s1).max(p2 - s2);
            let scale = s1.max(s2).min(38 - integral);
            // Set operators retain the left exact type. Conditional branches
            // take the right type when it already spans the common domain.
            let first_fixed = matches!(cur, SqlType::Decimal { .. } | SqlType::Numeric { .. });
            let next_fixed = matches!(next, SqlType::Decimal { .. } | SqlType::Numeric { .. });
            let family = if !first_fixed || (next_fixed && !set_operation && (integral + scale, scale) == (p2, s2)) {
                next
            } else {
                &cur
            };
            return family.with_decimal_shape((integral + scale) as u8, scale as u8);
        }
        if matches!(cur, SqlType::Money | SqlType::SmallMoney)
            || matches!(next, SqlType::Money | SqlType::SmallMoney)
        {
            return if cur == SqlType::Money || *next == SqlType::Money { SqlType::Money } else { SqlType::SmallMoney };
        }
        return widen_numeric(&cur, next);
    }
    if matches!(cur, SqlType::VarChar(_) | SqlType::Char(_))
        && matches!(next, SqlType::NVarChar(_) | SqlType::NChar(_))
    {
        return SqlType::NVarChar(None);
    }
    cur
}

pub(super) fn widen_numeric(a: &SqlType, b: &SqlType) -> SqlType {
    match (a, b) {
        (SqlType::Float, _) | (_, SqlType::Float) => SqlType::Float,
        (SqlType::Real, _) | (_, SqlType::Real) => SqlType::Real,
        (SqlType::BigInt, _) | (_, SqlType::BigInt) => SqlType::BigInt,
        (SqlType::Int, _) | (_, SqlType::Int) => SqlType::Int,
        (SqlType::SmallInt, _) | (_, SqlType::SmallInt) => SqlType::SmallInt,
        (SqlType::TinyInt, _) | (_, SqlType::TinyInt) => SqlType::TinyInt,
        (SqlType::Bit, SqlType::Bit) => SqlType::Bit,
        _ => SqlType::Int,
    }
}

/// Literal integers contribute their own precision when combined with a
/// decimal. Explicitly typed INT expressions contribute all ten digits.
fn decimal_operand(expr: &Expr, ty: &SqlType, parameterized: bool) -> (i32, i32) {
    // NULLIF and COALESCE return the literal as it is.
    let value = match expr {
        Expr::FunctionCall { name, args, over: None, .. } if ["NULLIF", "COALESCE"].iter().any(|f| name.table_name().same_name(f)) =>
            if let Some(FunctionArg::Expr(first)) = args.first() { first } else { expr },
        _ => expr,
    };
    if !parameterized && ty.is_integer() && let Some(digits) = literal_digits(value) {
        return (digits, 0);
    }
    ty.precision_and_scale()
}

fn literal_digits(expr: &Expr) -> Option<i32> {
    match expr {
        Expr::Unary { op: UnaryOp::Plus | UnaryOp::Minus, expr } => literal_digits(expr),
        Expr::Int(text) => Some(i32::try_from(text.trim_start_matches('0').len()).unwrap_or(10).max(1)),
        _ => None,
    }
}

/// An integer literal is as wide as its digits when the common type of the
/// values is a decimal. True if there is one: its conversion makes the result
/// nullable.
pub(crate) fn fit_integer_literals<'a>(values: impl IntoIterator<Item = &'a Expr>, types: &mut [SqlType]) -> bool {
    let mut fitted = false;
    if !types.iter().any(|ty| matches!(ty, SqlType::Decimal { .. } | SqlType::Numeric { .. })) {
        return fitted;
    }
    for (value, ty) in values.into_iter().zip(types) {
        if *ty == SqlType::Int && let Some(digits) = literal_digits(value) {
            *ty = SqlType::Numeric { precision: u8::try_from(digits).unwrap_or(38), scale: 0 };
            fitted = true;
        }
    }
    fitted
}

/// Money keeps its scale unless a decimal operand widens the result.
fn money_result(l: &SqlType, r: &SqlType) -> Option<SqlType> {
    let money = |ty: &SqlType| matches!(ty, SqlType::Money | SqlType::SmallMoney);
    let joins = |ty: &SqlType| money(ty) || ty.is_integer() || matches!(ty, SqlType::Bit | SqlType::Null);
    if !(money(l) || money(r)) || !joins(l) || !joins(r) {
        return None;
    }
    Some(if *l == SqlType::Money || *r == SqlType::Money { SqlType::Money } else { SqlType::SmallMoney })
}

pub(super) fn decimal_arithmetic(
    op: BinaryOp, left: &Expr, right: &Expr, l: &BoundExpr, r: &BoundExpr,
    parameterized: bool,
) -> Result<BoundExpr, SqlError> {
    if let Some(sql_type) = money_result(&l.sql_type, &r.sql_type) {
        let symbol = match op {
            BinaryOp::Add => '+',
            BinaryOp::Sub => '-',
            BinaryOp::Mul => '*',
            BinaryOp::Div => '/',
            BinaryOp::Mod => '%',
            _ => return Err(SqlError::internal("Invalid money operation")),
        };
        let small = u8::from(sql_type == SqlType::SmallMoney);
        let wide = u8::from(l.sql_type == SqlType::BigInt || r.sql_type == SqlType::BigInt);
        let sql = format!("tsql_money({}, {}, '{symbol}', {small}, {wide})", l.sql, r.sql);
        return Ok(BoundExpr { sql, sql_type, nullable: true });
    }
    let (p1, s1) = decimal_operand(left, &l.sql_type, parameterized);
    let (p2, s2) = decimal_operand(right, &r.sql_type, parameterized);
    let (a, b) = (p1 - s1, p2 - s2);
    let (name, integral, raw_scale, carry) = match op {
        BinaryOp::Add => ("add", a.max(b), s1.max(s2), 1),
        BinaryOp::Sub => ("sub", a.max(b), s1.max(s2), 1),
        BinaryOp::Mul => ("mul", a + b + 1, s1 + s2, 0),
        BinaryOp::Div => ("div", a + s2, (s1 + p2 + 1).max(6), 0),
        BinaryOp::Mod => ("mod", a.min(b), s1.max(s2), 0),
        _ => return Err(SqlError::internal("Invalid decimal operation")),
    };
    let product = matches!(op, BinaryOp::Mul | BinaryOp::Div);
    let available = (38 - integral).max(if product { 6 } else { 0 });
    let scale = u8::try_from(raw_scale.min(available))
        .map_err(|_| SqlError::arithmetic_overflow("Invalid decimal scale"))?;
    let precision = u8::try_from((integral + raw_scale + carry).clamp(1, 38))
        .map_err(|_| SqlError::arithmetic_overflow("Invalid decimal precision"))?;
    let numeric = matches!(l.sql_type, SqlType::Numeric { .. }) || matches!(r.sql_type, SqlType::Numeric { .. });
    let sql_type = SqlType::fixed_decimal(precision, scale, numeric);
    let sql = if op == BinaryOp::Mod {
        format!("tsql_dec_mod({}, {})", l.sql, r.sql)
    } else {
        format!("tsql_dec_{name}({}, {}, {precision}, {scale})", l.sql, r.sql)
    };
    // Exact arithmetic can yield NULL under arithmetic error settings
    // even with two non-nullable operands. Preserve that in result metadata.
    Ok(BoundExpr { sql, sql_type, nullable: true })
}

pub fn lower_correlated_subquery(
    sq: &pockettsql_parser::SelectStmt,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<crate::binder::BoundQuery, SqlError> {
    let prev = std::mem::take(&mut ctx.outer_scope);
    // Expression scopes already include their inherited suffix. Never
    // append it again at each nesting level.
    let local = scope.strip_suffix(prev.as_slice()).unwrap_or(scope);
    ctx.outer_widths.push(local.len());
    let clause = (!std::mem::take(&mut ctx.applies)).then_some(ctx.clause);
    ctx.outer_clauses.push(clause);
    let mut combined = local.to_vec();
    combined.extend(prev.iter().cloned());
    ctx.outer_scope = combined;
    ctx.outer_semantics.push(ctx.relation_semantics.clone());
    ctx.natural_order = false;
    let res = crate::binder::lower_select_with_ctx(sq, ctx);
    ctx.outer_semantics.pop();
    ctx.outer_widths.pop();
    ctx.outer_clauses.pop();
    ctx.outer_scope = prev;
    res
}

pub fn lower_comparison_operand(
    expr: &Expr,
    target_ty: &SqlType,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    if matches!(target_ty, SqlType::UniqueIdentifier) || target_ty.is_decimal() {
        return normalize_literal_for_column(expr, target_ty, ctx, scope);
    }
    lower_expr(expr, ctx, scope)
}

pub fn normalize_literal_for_column(
    expr: &Expr,
    target_col: &SqlType,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    if matches!(target_col, SqlType::UniqueIdentifier) {
        if let Expr::String { value, .. } = expr && let Ok(bytes) = parse_guid_str(value) {
            let idx = ctx.push_param(SqlValue::Guid(bytes));
            return Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::UniqueIdentifier,
                nullable: false,
            });
        }
        let be = lower_expr(expr, ctx, scope)?;
        if be.sql_type.is_string() && !matches!(be.sql_type, SqlType::Text | SqlType::NText) {
            let spec_idx = ctx.push_param(SqlValue::String(SqlType::UniqueIdentifier.serialize_spec()));
            return Ok(BoundExpr {
                sql: format!("tsql_convert(?{spec_idx}, {}, 0, 0)", be.sql),
                sql_type: SqlType::UniqueIdentifier,
                nullable: be.nullable,
            });
        }
        return Ok(be);
    }
    if target_col.is_decimal()
        && let Expr::String { value, .. } = expr
    {
        // An invalid literal only fails for a row that needs it.
        let bound = lower_expr(expr, ctx, scope)?;
        let text = SqlValue::String(value.clone());
        if let Ok(number) = pockettsql_types::convert::convert(&text, &bound.sql_type, target_col, false) {
            let idx = ctx.push_param(number);
            return Ok(BoundExpr { sql: format!("?{idx}"), sql_type: target_col.clone(), nullable: false });
        }
        return Ok(bound);
    }
    if matches!(target_col, SqlType::Json) {
        let be = lower_expr(expr, ctx, scope)?;
        if matches!(expr, Expr::Null) {
            return Ok(be);
        }
        return Ok(BoundExpr {
            sql: format!("tsql_json_validate({})", be.sql),
            sql_type: SqlType::Json,
            nullable: be.nullable,
        });
    }
    if let SqlType::Vector(dims) = target_col {
        let be = lower_expr(expr, ctx, scope)?;
        if matches!(expr, Expr::Null) {
            return Ok(be);
        }
        return Ok(BoundExpr {
            sql: format!("tsql_vector_cast({}, {dims})", be.sql),
            sql_type: SqlType::Vector(*dims),
            nullable: be.nullable,
        });
    }
    if matches!(
        target_col,
        SqlType::Date
            | SqlType::Time(_)
            | SqlType::DateTime
            | SqlType::SmallDateTime
            | SqlType::DateTime2(_)
            | SqlType::DateTimeOffset(_)
    ) {
        let be = lower_expr(expr, ctx, scope)?;
        if matches!(expr, Expr::Null) || be.sql_type == SqlType::Null {
            return Ok(be);
        }
        if be.sql_type == *target_col {
            return Ok(be);
        }
        if be.sql_type == SqlType::SqlVariant {
            return Err(SqlError::implicit_variant(target_col.sql_server_name()));
        }
        be.sql_type.validate_assignment_pair(target_col)?;
        let hint = conversion_source(&be.sql_type, target_col);
        let spec_idx = ctx.push_param(SqlValue::String(target_col.serialize_spec()));
        return Ok(BoundExpr {
            sql: format!("tsql_convert(?{spec_idx}, {}, 0, 0{hint})", be.sql),
            sql_type: target_col.clone(),
            nullable: be.nullable,
        });
    }
    let _ = sql_value_to_sqlite_param(&SqlValue::Null);
    lower_expr(expr, ctx, scope)
}

pub(super) fn infer_expr_collation(expr: &Expr, ctx: &BindContext<'_>) -> Option<String> {
    projected_collation(expr, ctx).map(str::to_owned)
}

// Only follow operations whose character result inherits one source.
// Numeric conversions terminate the chain, even inside another text cast.
pub(crate) fn text_input(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Cast { expr, sql_type, .. } | Expr::Convert { expr, sql_type, .. }
            if sql_type.is_string() => Some(expr.as_ref()),
        Expr::FunctionCall { name, args, .. } if name.parts.len() == 1
            && ["LEFT", "RIGHT", "SUBSTRING", "STUFF", "LTRIM", "RTRIM", "REVERSE",
                "UPPER", "LOWER", "REPLACE", "REPLICATE", "TRIM", "TRANSLATE", "NULLIF", "MIN", "MAX",
                "STRING_AGG", "LAG", "LEAD", "FIRST_VALUE", "LAST_VALUE"].iter()
                .any(|f| name.table_name().same_name(f))
            && let Some(FunctionArg::Expr(first)) = args.first() => Some(first),
        _ => None,
    }
}

/// Whether an expression makes its text. SQLite compares such a value byte
/// by byte unless the expression names a collation.
pub(crate) fn computes_text(expr: &Expr) -> bool {
    matches!(expr, Expr::FunctionCall { .. } | Expr::BinaryOp { .. } | Expr::Case { .. } | Expr::MethodCall { .. })
        || text_input(expr).is_some()
}

pub fn text_source(mut expr: &Expr) -> &Expr {
    while let Some(input) = text_input(expr) {
        expr = input;
    }
    expr
}

/// `char` and `varchar` values with different implicit collations have no
/// common code page.
pub(super) fn check_common_collation<'a>(
    parts: impl IntoIterator<Item = &'a Expr>, ty: &SqlType, operator: &str, ctx: &BindContext<'_>,
) -> Result<(), SqlError> {
    if !ty.is_ansi() {
        return Ok(());
    }
    let mut all: crate::binder::ProjectionSemantics = Default::default();
    let mut conflict = None;
    for part in parts {
        let info = text_semantics(part, ctx);
        match all.combine(info, operator) {
            Ok(both) => all = both,
            Err(_) => conflict = all.collation.zip(info.collation),
        }
        all.explicit_collation |= info.explicit_collation;
    }
    match conflict {
        Some((left, right)) if !all.explicit_collation => Err(unresolved_collation(left, right, ty, operator)),
        _ => Ok(()),
    }
}

pub(crate) fn unresolved_collation(left: &str, right: &str, ty: &SqlType, operator: &str) -> SqlError {
    let name = ty.sql_server_name();
    SqlError::new(457, 16, 1, format!(
        "Implicit conversion of {name} value to {name} cannot be performed because the collation of the value is unresolved due to a collation conflict between \"{right}\" and \"{left}\" in {operator} operator."
    ))
}

fn preferred_semantics<'a>(
    parts: impl IntoIterator<Item = &'a Expr>, ctx: &BindContext<'_>,
) -> crate::binder::ProjectionSemantics {
    parts.into_iter().map(|part| text_semantics(part, ctx))
        .max_by_key(|info| (info.explicit_collation, info.collation.is_some())).unwrap_or_default()
}

pub(crate) fn text_semantics(expr: &Expr, ctx: &BindContext<'_>) -> crate::binder::ProjectionSemantics {
    match text_source(expr) {
        Expr::FunctionCall { name, args, .. } if name.parts.len() == 1
            && ["CONCAT", "CONCAT_WS", "COALESCE", "ISNULL", "GREATEST", "LEAST"].iter().any(|f| name.table_name().same_name(f)) => {
            preferred_semantics(args.iter().filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e), _ => None,
            }), ctx)
        }
        Expr::FunctionCall { name, args, .. } if name.parts.len() == 1
            && ["IIF", "CHOOSE"].iter().any(|f| name.table_name().same_name(f)) => {
            preferred_semantics(args.iter().skip(1).filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e), _ => None,
            }), ctx)
        }
        Expr::BinaryOp { op: BinaryOp::Add, left, right } => preferred_semantics([left.as_ref(), right.as_ref()], ctx),
        Expr::Case { when_clauses, else_clause, .. } =>
            preferred_semantics(when_clauses.iter().map(|(_, value)| value).chain(else_clause.as_deref()), ctx),
        Expr::Collate { collation, .. } => crate::binder::ProjectionSemantics {
            collation: pockettsql_types::canonical_collation_name(collation),
            explicit_collation: true,
            source: 0,
            raw_json: false,
            user_type: None,
        },
        Expr::Ident(id) | Expr::QuotedIdent(id) => ctx.column_semantics(None, id),
        Expr::CompoundIdent(parts) if let Some(id) = parts.last() => ctx.column_semantics(
            parts.iter().rev().nth(1).map(String::as_str), id,
        ),
        _ => Default::default(),
    }
}

/// The alias type of a value. A computed value has none.
pub(crate) fn user_type(expr: &Expr, ctx: &BindContext<'_>) -> Option<i32> {
    match expr {
        Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_) => text_semantics(expr, ctx).user_type,
        Expr::Var(name) => ctx.parameter_alias(name),
        Expr::FunctionCall { name, args, .. } if name.parts.len() == 1
            && ["ISNULL", "MIN", "MAX"].iter().any(|f| name.table_name().same_name(f)) => match args.first() {
            Some(FunctionArg::Expr(value)) => user_type(value, ctx),
            _ => None,
        },
        _ => None,
    }
}

/// The code page of the text of an expression.
pub(crate) fn code_page(expr: &Expr, ctx: &BindContext<'_>) -> u16 {
    projected_collation(expr, ctx).and_then(pockettsql_types::CollationInfo::find).unwrap_or_else(database_collation).code_page
}

pub(crate) fn projected_collation(expr: &Expr, ctx: &BindContext<'_>) -> Option<&'static str> {
    text_semantics(expr, ctx).collation
}

pub(super) fn membership_collation(
    expr: &Expr, sub: &crate::binder::BoundQuery, operation: &str, ctx: &BindContext<'_>,
) -> Result<Option<String>, SqlError> {
    let outer = text_semantics(expr, ctx);
    let inner = sub.projection_semantics.first().copied().unwrap_or_default();
    Ok(outer.combine(inner, operation)?.collation.map(str::to_owned))
}

/// The server names the right operand first.
pub(crate) fn collation_conflict(left: &str, right: &str, operation: &str) -> SqlError {
    SqlError::new(468, 16, 9, format!(
        "Cannot resolve the collation conflict between \"{right}\" and \"{left}\" in the {operation} operation."
    ))
}

/// Explicit COLLATE outranks implicit columns, which outrank coercible
/// literals. Inspect all explicit operands first so list order cannot decide.
pub(super) fn comparison_collation<'a>(
    operands: impl IntoIterator<Item = &'a Expr> + Clone,
    operation: &str,
    ctx: &BindContext<'_>,
) -> Result<String, SqlError> {
    for explicit in [true, false] {
        let mut chosen: Option<&str> = None;
        for operand in operands.clone() {
            let info = text_semantics(operand, ctx);
            if info.explicit_collation != explicit {
                continue;
            }
            let Some(name) = info.collation else { continue };
            if let Some(previous) = chosen && previous != name {
                return Err(collation_conflict(previous, name, operation));
            }
            chosen = Some(name);
        }
        if let Some(name) = chosen {
            return Ok(name.to_owned());
        }
    }
    Ok(database_collation().name.into())
}

pub(super) fn lower_ident_expr(
    name: &str,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
    identity: &mut bool,
) -> Result<BoundExpr, SqlError> {
    // An OUTPUT list reads a column only through the name of its table.
    let found = if ctx.output_object.is_some() { Err(SqlError::invalid_column(name)) } else { resolve_scope_col(None, name, scope, ctx) };
    match found {
        Ok(col) => {
            ctx.check_output_column(col.qualifier.as_deref())?;
            *identity = col.is_identity;
            Ok(BoundExpr { sql: col.sql_ref(), sql_type: col.sql_type, nullable: col.nullable })
        },
        Err(_)
            if name.eq_ignore_ascii_case("CURRENT_USER")
                || name.eq_ignore_ascii_case("SESSION_USER")
                || name.eq_ignore_ascii_case("USER") =>
        {
            let u_idx = ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
            Ok(BoundExpr {
                sql: format!("?{u_idx}"),
                sql_type: SqlType::NVarChar(Some(128)),
                nullable: true,
            })
        }
        Err(_) if name.eq_ignore_ascii_case("SYSTEM_USER") => Ok(BoundExpr {
            sql: "tsql_suser_sname()".into(),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        }),
        Err(_) if name.eq_ignore_ascii_case("CURRENT_TIME") => Err(reserved_word(name)),
        Err(_) if name.eq_ignore_ascii_case("CURRENT_DATE") => {
            if ctx.vars.compat_level() < 170 {
                return Err(reserved_word(name));
            }
            Ok(BoundExpr {
                sql: "tsql_current_date()".into(),
                sql_type: SqlType::Date,
                nullable: false,
            })
        }
        Err(_) if name.eq_ignore_ascii_case("CURRENT_TIMESTAMP") => Ok(BoundExpr {
            sql: "tsql_getdate()".into(),
            sql_type: SqlType::DateTime,
            nullable: false,
        }),
        Err(e) => Err(e),
    }
}

fn reserved_word(name: &str) -> SqlError {
    SqlError::new(156, 15, 1, format!("Incorrect syntax near the keyword '{name}'."))
}
