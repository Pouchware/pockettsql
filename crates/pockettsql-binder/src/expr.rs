use std::collections::HashMap;

use pockettsql_catalog::find_fulltext_index;
use pockettsql_parser::{
    AssignOp, BinaryOp, Expr, FunctionArg, FunctionKind, ObjectName, Quantifier, Stmt, UnaryOp,
};
use pockettsql_types::{SqlDecimal, SqlError, SqlType, SqlValue, parse_guid_str};

use crate::binder::{BindContext, ScopeColumn};
use crate::lower::{sql_value_to_sqlite_param, sqlite_ident};
use crate::subst::subst_expr;

#[derive(Debug, Clone)]
pub struct BoundExpr {
    pub sql: String,
    pub sql_type: SqlType,
    pub nullable: bool,
}

pub fn lower_expr(
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    match expr {
        Expr::Null => Ok(BoundExpr {
            sql: "NULL".into(),
            sql_type: SqlType::Null,
            nullable: true,
        }),
        Expr::Bool(b) => {
            let idx = ctx.push_param(SqlValue::Bit(*b));
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::Bit,
                nullable: false,
            })
        }
        Expr::Int(s) => {
            if let Ok(v) = s.parse::<i32>() {
                let idx = ctx.push_param(SqlValue::Int(v));
                Ok(BoundExpr {
                    sql: format!("?{idx}"),
                    sql_type: SqlType::Int,
                    nullable: false,
                })
            } else if let Ok(v) = s.parse::<i64>() {
                let idx = ctx.push_param(SqlValue::BigInt(v));
                Ok(BoundExpr {
                    sql: format!("?{idx}"),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                })
            } else {
                let d = SqlDecimal::parse(s)?;
                let idx = ctx.push_param(SqlValue::Decimal(d));
                Ok(BoundExpr {
                    sql: format!("?{idx}"),
                    sql_type: SqlType::Decimal {
                        precision: 38,
                        scale: 0,
                    },
                    nullable: false,
                })
            }
        }
        Expr::Float(s) => {
            if s.contains('e') || s.contains('E') {
                let f = s
                    .parse::<f64>()
                    .map_err(|_| SqlError::conversion_failed(s, "float"))?;
                let idx = ctx.push_param(SqlValue::Float(f));
                Ok(BoundExpr {
                    sql: format!("?{idx}"),
                    sql_type: SqlType::Float,
                    nullable: false,
                })
            } else {
                let d = SqlDecimal::parse(s)?;
                let scale = d.scale;
                let idx = ctx.push_param(SqlValue::Decimal(d));
                Ok(BoundExpr {
                    sql: format!("?{idx}"),
                    sql_type: SqlType::Decimal {
                        precision: 38,
                        scale,
                    },
                    nullable: false,
                })
            }
        }
        Expr::String { value, is_unicode } => {
            let len = value.chars().count().clamp(1, 4000) as u16;
            let ty = if *is_unicode {
                SqlType::NVarChar(Some(len))
            } else {
                SqlType::VarChar(Some(len))
            };
            let idx = ctx.push_param(SqlValue::String(value.clone()));
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: ty,
                nullable: false,
            })
        }
        Expr::Binary(b) => {
            let len = b.len().clamp(1, 8000) as u16;
            let idx = ctx.push_param(SqlValue::Binary(b.clone()));
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::VarBinary(Some(len)),
                nullable: false,
            })
        }
        Expr::Var(name) => {
            let (ty, val) = ctx.resolve_var(name)?;
            let idx = ctx.push_var_param(name, val);
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: ty,
                nullable: true,
            })
        }
        Expr::SysVar(name) => {
            ctx.has_volatile_sysvar = true;
            let (ty, val) = ctx.resolve_sys_var(name)?;
            let idx = ctx.push_param(val);
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: ty,
                nullable: false,
            })
        }
        Expr::QuotedIdent(name) => {
            if !ctx.vars.quoted_identifier() {
                let idx = ctx.push_param(SqlValue::String(name.clone()));
                Ok(BoundExpr {
                    sql: format!("?{idx}"),
                    sql_type: SqlType::VarChar(None),
                    nullable: false,
                })
            } else {
                lower_ident_expr(name, ctx, scope)
            }
        }
        Expr::Ident(name) => lower_ident_expr(name, ctx, scope),
        Expr::CompoundIdent(parts) => {
            let col_name = parts.last().map(|s| s.as_str()).unwrap_or("");
            if parts.len() == 2 && col_name == "__pockettsql_tgt_rowid" {
                return Ok(BoundExpr {
                    sql: format!("{}.rowid", sqlite_ident(&parts[0])),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                });
            }
            let qual = if parts.len() >= 2 {
                Some(parts[parts.len() - 2].as_str())
            } else {
                None
            };
            match resolve_scope_col(qual, col_name, scope, ctx.outer_scope.len()) {
                Ok(col) => Ok(BoundExpr {
                    sql: col.sql_ref(),
                    sql_type: col.sql_type,
                    nullable: col.nullable,
                }),
                Err(_orig_err)
                    if parts.len() >= 2
                        && matches!(
                            col_name.to_ascii_uppercase().as_str(),
                            "STX" | "STY" | "LAT" | "LONG" | "STSRID"
                        ) =>
                {
                    let mut prefix = parts[..parts.len() - 1].to_vec();
                    let tgt_e = if prefix.len() == 1 {
                        Expr::Ident(prefix.remove(0))
                    } else {
                        Expr::CompoundIdent(prefix)
                    };
                    let target_be = lower_expr(&tgt_e, ctx, scope)?;
                    lower_method_call(target_be, col_name, &[], ctx, scope)
                }
                Err(e) => Err(e),
            }
        }
        Expr::Unary { op, expr } => {
            let inner = lower_expr(expr, ctx, scope)?;
            match op {
                UnaryOp::Plus => Ok(inner),
                UnaryOp::Minus => {
                    if inner.sql_type.is_decimal() {
                        Ok(BoundExpr {
                            sql: format!("tsql_dec_neg({})", inner.sql),
                            sql_type: inner.sql_type,
                            nullable: inner.nullable,
                        })
                    } else {
                        Ok(BoundExpr {
                            sql: format!("(-({}))", inner.sql),
                            sql_type: inner.sql_type,
                            nullable: inner.nullable,
                        })
                    }
                }
                UnaryOp::Not => Ok(BoundExpr {
                    sql: format!("(NOT ({}))", inner.sql),
                    sql_type: SqlType::Bit,
                    nullable: inner.nullable,
                }),
                UnaryOp::BitNot => Ok(BoundExpr {
                    sql: format!("(~({}))", inner.sql),
                    sql_type: inner.sql_type,
                    nullable: inner.nullable,
                }),
            }
        }
        Expr::BinaryOp { op, left, right } => {
            let mut l = lower_expr(left, ctx, scope)?;
            let mut r = lower_expr(right, ctx, scope)?;
            let nullable = l.nullable || r.nullable;

            // Normalize string literal compared against UniqueIdentifier
            if matches!(l.sql_type, SqlType::UniqueIdentifier) && r.sql_type.is_string() {
                if let Expr::String { value, .. } = right.as_ref()
                    && let Ok(bytes) = parse_guid_str(value) {
                        let idx = ctx.push_param(SqlValue::Guid(bytes));
                        r.sql = format!("?{idx}");
                        r.sql_type = SqlType::UniqueIdentifier;
                    }
            } else if matches!(r.sql_type, SqlType::UniqueIdentifier) && l.sql_type.is_string()
                && let Expr::String { value, .. } = left.as_ref()
                    && let Ok(bytes) = parse_guid_str(value) {
                        let idx = ctx.push_param(SqlValue::Guid(bytes));
                        l.sql = format!("?{idx}");
                        l.sql_type = SqlType::UniqueIdentifier;
                    }

            let is_dt_arith = |ty: &SqlType| {
                matches!(
                    ty,
                    SqlType::DateTime
                        | SqlType::SmallDateTime
                        | SqlType::DateTime2(_)
                        | SqlType::Date
                        | SqlType::DateTimeOffset(_)
                        | SqlType::Time(_)
                )
            };

            match op {
                BinaryOp::Add => {
                    if (is_dt_arith(&l.sql_type)
                        && (r.sql_type.is_numeric() || is_dt_arith(&r.sql_type)))
                        || (is_dt_arith(&r.sql_type) && l.sql_type.is_numeric())
                    {
                        Ok(BoundExpr {
                            sql: format!("tsql_date_arith(({}), ({}), 1)", l.sql, r.sql),
                            sql_type: SqlType::DateTime,
                            nullable,
                        })
                    } else if l.sql_type.is_string() || r.sql_type.is_string() {
                        let sql = if !ctx.vars.concat_null_yields_null() {
                            format!(
                                "(COALESCE(CAST(({}) AS TEXT), '') || COALESCE(CAST(({}) AS TEXT), ''))",
                                l.sql, r.sql
                            )
                        } else {
                            format!("(({}) || ({}))", l.sql, r.sql)
                        };
                        Ok(BoundExpr {
                            sql,
                            sql_type: SqlType::NVarChar(None),
                            nullable,
                        })
                    } else if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                        let scale = match (&l.sql_type, &r.sql_type) {
                            (
                                SqlType::Decimal { scale: s1, .. },
                                SqlType::Decimal { scale: s2, .. },
                            ) => (*s1).max(*s2),
                            (SqlType::Decimal { scale, .. }, _)
                            | (_, SqlType::Decimal { scale, .. }) => *scale,
                            _ => 4,
                        };
                        Ok(BoundExpr {
                            sql: format!("tsql_dec_add({}, {})", l.sql, r.sql),
                            sql_type: SqlType::Decimal {
                                precision: 38,
                                scale,
                            },
                            nullable,
                        })
                    } else {
                        Ok(BoundExpr {
                            sql: format!("(({}) + ({}))", l.sql, r.sql),
                            sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                            nullable,
                        })
                    }
                }
                BinaryOp::Concat => {
                    if ctx.vars.compat_level() < 170 {
                        return Err(SqlError::syntax("Incorrect syntax near '||'.", 1));
                    }
                    Ok(BoundExpr {
                        sql: format!(
                            "(CASE WHEN ({a}) IS NULL OR ({b}) IS NULL THEN NULL ELSE CAST(({a}) AS TEXT) || CAST(({b}) AS TEXT) END)",
                            a = l.sql,
                            b = r.sql
                        ),
                        sql_type: SqlType::NVarChar(None),
                        nullable: l.nullable || r.nullable,
                    })
                }
                BinaryOp::Sub => {
                    if is_dt_arith(&l.sql_type)
                        && (r.sql_type.is_numeric() || is_dt_arith(&r.sql_type))
                    {
                        Ok(BoundExpr {
                            sql: format!("tsql_date_arith(({}), ({}), -1)", l.sql, r.sql),
                            sql_type: SqlType::DateTime,
                            nullable,
                        })
                    } else if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                        let scale = dec_scale(&l.sql_type).max(dec_scale(&r.sql_type));
                        Ok(BoundExpr {
                            sql: format!("tsql_dec_sub({}, {})", l.sql, r.sql),
                            sql_type: SqlType::Decimal {
                                precision: 38,
                                scale,
                            },
                            nullable,
                        })
                    } else {
                        Ok(BoundExpr {
                            sql: format!("(({}) - ({}))", l.sql, r.sql),
                            sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                            nullable,
                        })
                    }
                }
                BinaryOp::Mul => {
                    if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                        let scale = (dec_scale(&l.sql_type) + dec_scale(&r.sql_type)).min(38);
                        Ok(BoundExpr {
                            sql: format!("tsql_dec_mul({}, {})", l.sql, r.sql),
                            sql_type: SqlType::Decimal {
                                precision: 38,
                                scale,
                            },
                            nullable,
                        })
                    } else {
                        Ok(BoundExpr {
                            sql: format!("(({}) * ({}))", l.sql, r.sql),
                            sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                            nullable,
                        })
                    }
                }
                BinaryOp::Div => {
                    if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                        Ok(BoundExpr {
                            sql: format!("tsql_dec_div({}, {})", l.sql, r.sql),
                            sql_type: SqlType::Decimal {
                                precision: 38,
                                scale: 6,
                            },
                            nullable,
                        })
                    } else if l.sql_type.is_integer() && r.sql_type.is_integer() {
                        Ok(BoundExpr {
                            sql: format!("tsql_idiv({}, {})", l.sql, r.sql),
                            sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                            nullable,
                        })
                    } else {
                        let suppress = ctx.vars.arithignore()
                            || (!ctx.vars.arithabort() && !ctx.vars.ansi_warnings());
                        let sql = if suppress {
                            format!(
                                "(CASE WHEN CAST(({r}) AS REAL) = 0.0 THEN NULL ELSE (({l}) / ({r})) END)",
                                l = l.sql,
                                r = r.sql
                            )
                        } else {
                            format!("(({}) / ({}))", l.sql, r.sql)
                        };
                        Ok(BoundExpr {
                            sql,
                            sql_type: SqlType::Float,
                            nullable,
                        })
                    }
                }
                BinaryOp::Mod => {
                    if l.sql_type.is_integer() && r.sql_type.is_integer() {
                        Ok(BoundExpr {
                            sql: format!("tsql_imod({}, {})", l.sql, r.sql),
                            sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                            nullable,
                        })
                    } else if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                        let scale = dec_scale(&l.sql_type).max(dec_scale(&r.sql_type));
                        Ok(BoundExpr {
                            sql: format!("tsql_dec_mod({}, {})", l.sql, r.sql),
                            sql_type: SqlType::Decimal {
                                precision: 38,
                                scale,
                            },
                            nullable,
                        })
                    } else {
                        Ok(BoundExpr {
                            sql: format!("(({}) % ({}))", l.sql, r.sql),
                            sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                            nullable,
                        })
                    }
                }
                BinaryOp::BitAnd => Ok(BoundExpr {
                    sql: format!("(({}) & ({}))", l.sql, r.sql),
                    sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                    nullable,
                }),
                BinaryOp::BitOr => Ok(BoundExpr {
                    sql: format!("(({}) | ({}))", l.sql, r.sql),
                    sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                    nullable,
                }),
                BinaryOp::BitXor => Ok(BoundExpr {
                    sql: format!("(((({a}) | ({b})) - (({a}) & ({b}))))", a = l.sql, b = r.sql),
                    sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                    nullable,
                }),
                BinaryOp::Eq
                | BinaryOp::Neq
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge => {
                    let sym = match op {
                        BinaryOp::Eq => "=",
                        BinaryOp::Neq => "<>",
                        BinaryOp::Lt => "<",
                        BinaryOp::Le => "<=",
                        BinaryOp::Gt => ">",
                        BinaryOp::Ge => ">=",
                        _ => unreachable!(),
                    };
                    let use_ansi_null_off = !ctx.vars.ansi_nulls()
                        && matches!(op, BinaryOp::Eq | BinaryOp::Neq)
                        && (matches!(left.as_ref(), Expr::Null | Expr::Var(_))
                            || matches!(right.as_ref(), Expr::Null | Expr::Var(_)));
                    let eff_sym = if use_ansi_null_off {
                        if matches!(op, BinaryOp::Eq) { "IS" } else { "IS NOT" }
                    } else {
                        sym
                    };
                    let has_explicit_collate = matches!(left.as_ref(), Expr::Collate { .. })
                        || matches!(right.as_ref(), Expr::Collate { .. });
                    if l.sql_type == SqlType::SqlVariant {
                        l.sql = format!("tsql_variant_unwrap({})", l.sql);
                    }
                    if r.sql_type == SqlType::SqlVariant {
                        r.sql = format!("tsql_variant_unwrap({})", r.sql);
                    }
                    let sql = if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                        if use_ansi_null_off {
                            let eq_expr = format!(
                                "((({}) IS NULL AND ({}) IS NULL) OR (tsql_dec_cmp({}, {}) = 0))",
                                l.sql, r.sql, l.sql, r.sql
                            );
                            if matches!(op, BinaryOp::Eq) {
                                eq_expr
                            } else {
                                format!("(NOT {eq_expr})")
                            }
                        } else {
                            format!("(tsql_dec_cmp({}, {}) {} 0)", l.sql, r.sql, sym)
                        }
                    } else if matches!(l.sql_type, SqlType::DateTimeOffset(_))
                        || matches!(r.sql_type, SqlType::DateTimeOffset(_))
                    {
                        format!(
                            "(({}) {} ({}) COLLATE DateTimeOffset_UTC)",
                            l.sql, eff_sym, r.sql
                        )
                    } else if matches!(l.sql_type, SqlType::HierarchyId)
                        || matches!(r.sql_type, SqlType::HierarchyId)
                    {
                        format!(
                            "(({}) {} ({}) COLLATE TSQL_HIERARCHYID)",
                            l.sql, eff_sym, r.sql
                        )
                    } else if matches!(
                        l.sql_type,
                        SqlType::Binary(_) | SqlType::VarBinary(_)
                    ) && matches!(
                        r.sql_type,
                        SqlType::Binary(_) | SqlType::VarBinary(_)
                    ) {
                        if use_ansi_null_off {
                            let eq_expr = format!(
                                "((({}) IS NULL AND ({}) IS NULL) OR (tsql_bin_cmp({}, {}) = 0))",
                                l.sql, r.sql, l.sql, r.sql
                            );
                            if matches!(op, BinaryOp::Eq) {
                                eq_expr
                            } else {
                                format!("(NOT {eq_expr})")
                            }
                        } else {
                            format!("(tsql_bin_cmp({}, {}) {} 0)", l.sql, r.sql, sym)
                        }
                    } else if has_explicit_collate {
                        format!("(({}) {} ({}))", l.sql, eff_sym, r.sql)
                    } else if l.sql_type.is_string() && r.sql_type.is_numeric() {
                        let spec_idx = ctx.push_param(SqlValue::String(r.sql_type.serialize_spec()));
                        let conv_l = format!("tsql_convert(?{spec_idx}, {}, 0, 0)", l.sql);
                        format!("(({conv_l}) {eff_sym} ({}))", r.sql)
                    } else if r.sql_type.is_string() && l.sql_type.is_numeric() {
                        let spec_idx = ctx.push_param(SqlValue::String(l.sql_type.serialize_spec()));
                        let conv_r = format!("tsql_convert(?{spec_idx}, {}, 0, 0)", r.sql);
                        format!("(({}) {eff_sym} ({conv_r}))", l.sql)
                    } else if l.sql_type.is_string() || r.sql_type.is_string() {
                        let coll = infer_expr_collation(left, ctx)
                            .filter(|c| !c.eq_ignore_ascii_case("SQL_Latin1_General_CP1_CI_AS"))
                            .or_else(|| {
                                infer_expr_collation(right, ctx)
                                    .filter(|c| !c.eq_ignore_ascii_case("SQL_Latin1_General_CP1_CI_AS"))
                            })
                            .unwrap_or_else(|| "SQL_Latin1_General_CP1_CI_AS".to_string());
                        format!("(({}) {} ({}) COLLATE {coll})", l.sql, eff_sym, r.sql)
                    } else {
                        format!("(({}) {} ({}))", l.sql, eff_sym, r.sql)
                    };
                    Ok(BoundExpr {
                        sql,
                        sql_type: SqlType::Bit,
                        nullable,
                    })
                }
                BinaryOp::And => Ok(BoundExpr {
                    sql: format!("(({}) AND ({}))", l.sql, r.sql),
                    sql_type: SqlType::Bit,
                    nullable,
                }),
                BinaryOp::Or => Ok(BoundExpr {
                    sql: format!("(({}) OR ({}))", l.sql, r.sql),
                    sql_type: SqlType::Bit,
                    nullable,
                }),
            }
        }
        Expr::IsNull { expr, negated } => {
            let inner = lower_expr(expr, ctx, scope)?;
            let kw = if *negated { "IS NOT NULL" } else { "IS NULL" };
            Ok(BoundExpr {
                sql: format!("(({}) {kw})", inner.sql),
                sql_type: SqlType::Bit,
                nullable: false,
            })
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            if ctx.vars.compat_level() < 160 {
                return Err(SqlError::syntax("Incorrect syntax near 'DISTINCT'.", 1));
            }
            let l = lower_expr(left, ctx, scope)?;
            let r = lower_expr(right, ctx, scope)?;
            let sql = if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                if *negated {
                    format!(
                        "(CASE WHEN ({a}) IS NULL AND ({b}) IS NULL THEN 1 WHEN ({a}) IS NULL OR ({b}) IS NULL THEN 0 WHEN tsql_dec_cmp({a}, {b}) = 0 THEN 1 ELSE 0 END)",
                        a = l.sql,
                        b = r.sql
                    )
                } else {
                    format!(
                        "(CASE WHEN ({a}) IS NULL AND ({b}) IS NULL THEN 0 WHEN ({a}) IS NULL OR ({b}) IS NULL THEN 1 WHEN tsql_dec_cmp({a}, {b}) <> 0 THEN 1 ELSE 0 END)",
                        a = l.sql,
                        b = r.sql
                    )
                }
            } else if l.sql_type.is_string() || r.sql_type.is_string() {
                let coll = infer_expr_collation(left, ctx)
                    .filter(|c| !c.eq_ignore_ascii_case("SQL_Latin1_General_CP1_CI_AS"))
                    .or_else(|| {
                        infer_expr_collation(right, ctx)
                            .filter(|c| !c.eq_ignore_ascii_case("SQL_Latin1_General_CP1_CI_AS"))
                    })
                    .unwrap_or_else(|| "SQL_Latin1_General_CP1_CI_AS".to_string());
                let op = if *negated { "IS" } else { "IS NOT" };
                format!("((({}) COLLATE {coll}) {op} (({}) COLLATE {coll}))", l.sql, r.sql)
            } else {
                let op = if *negated { "IS" } else { "IS NOT" };
                format!("(({}) {op} ({}))", l.sql, r.sql)
            };
            Ok(BoundExpr {
                sql,
                sql_type: SqlType::Bit,
                nullable: false,
            })
        }
        Expr::JsonObject {
            pairs,
            absent_on_null,
        } => {
            let mut fn_args = vec![if *absent_on_null { "1" } else { "0" }.to_string()];
            for (k, v) in pairs {
                fn_args.push(lower_expr(k, ctx, scope)?.sql);
                let v_be = lower_expr(v, ctx, scope)?;
                let is_raw = matches!(v_be.sql_type, SqlType::Json)
                    || matches!(v, Expr::JsonObject { .. } | Expr::JsonArray { .. })
                    || matches!(v, Expr::FunctionCall { name, .. } if name.table_name().eq_ignore_ascii_case("JSON_QUERY"));
                fn_args.push(v_be.sql);
                fn_args.push(if is_raw { "1" } else { "0" }.to_string());
            }
            Ok(BoundExpr {
                sql: format!("tsql_json_object_typed({})", fn_args.join(", ")),
                sql_type: SqlType::Json,
                nullable: false,
            })
        }
        Expr::JsonArray {
            items,
            absent_on_null,
        } => {
            let mut fn_args = vec![if *absent_on_null { "1" } else { "0" }.to_string()];
            for item in items {
                let b = lower_expr(item, ctx, scope)?;
                let is_raw = matches!(b.sql_type, SqlType::Json)
                    || matches!(item, Expr::JsonObject { .. } | Expr::JsonArray { .. })
                    || matches!(item, Expr::FunctionCall { name, .. } if name.table_name().eq_ignore_ascii_case("JSON_QUERY"));
                fn_args.push(b.sql);
                fn_args.push(if is_raw { "1" } else { "0" }.to_string());
            }
            Ok(BoundExpr {
                sql: format!("tsql_json_array_typed({})", fn_args.join(", ")),
                sql_type: SqlType::Json,
                nullable: false,
            })
        }
        Expr::JsonObjectAgg {
            key,
            value,
            absent_on_null,
        } => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'JSON_OBJECTAGG' is not a recognized built-in function name.",
                ));
            }
            let bk = lower_expr(key, ctx, scope)?;
            let bv = lower_expr(value, ctx, scope)?;
            let abs = if *absent_on_null { 1 } else { 0 };
            Ok(BoundExpr {
                sql: format!(
                    "tsql_json_objectagg_finalize({abs}, GROUP_CONCAT(tsql_json_agg_pack_kv({}, {}), char(10)))",
                    bk.sql, bv.sql
                ),
                sql_type: SqlType::Json,
                nullable: true,
            })
        }
        Expr::JsonArrayAgg {
            value,
            order_by,
            absent_on_null,
        } => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'JSON_ARRAYAGG' is not a recognized built-in function name.",
                ));
            }
            let bv = lower_expr(value, ctx, scope)?;
            let ob_clause = if order_by.is_empty() {
                String::new()
            } else {
                let mut o_sqls = Vec::new();
                for o in order_by {
                    let bo = lower_expr(&o.expr, ctx, scope)?;
                    let dir = if o.asc { "ASC" } else { "DESC" };
                    o_sqls.push(format!("{} {dir}", bo.sql));
                }
                format!(" ORDER BY {}", o_sqls.join(", "))
            };
            let abs = if *absent_on_null { 1 } else { 0 };
            Ok(BoundExpr {
                sql: format!(
                    "tsql_json_arrayagg_finalize({abs}, GROUP_CONCAT(tsql_json_agg_pack_val({}), char(10){ob_clause}))",
                    bv.sql
                ),
                sql_type: SqlType::Json,
                nullable: true,
            })
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let lhs = lower_expr(expr, ctx, scope)?;
            let kw = if *negated { "NOT IN" } else { "IN" };
            let mut items = Vec::with_capacity(list.len());
            let coll = infer_expr_collation(expr, ctx)
                .filter(|c| !c.eq_ignore_ascii_case("SQL_Latin1_General_CP1_CI_AS"))
                .unwrap_or_else(|| "SQL_Latin1_General_CP1_CI_AS".to_string());
            for item in list {
                let b = lower_comparison_operand(item, &lhs.sql_type, ctx, scope)?;
                if lhs.sql_type.is_string() {
                    items.push(format!("{} COLLATE {coll}", b.sql));
                } else {
                    items.push(b.sql);
                }
            }
            Ok(BoundExpr {
                sql: format!("(({}) {kw} ({}))", lhs.sql, items.join(", ")),
                sql_type: SqlType::Bit,
                nullable: lhs.nullable,
            })
        }
        Expr::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            let lhs = lower_expr(expr, ctx, scope)?;
            let sub = lower_correlated_subquery(subquery, ctx, scope)?;
            let kw = if *negated { "NOT IN" } else { "IN" };
            Ok(BoundExpr {
                sql: format!("(({}) {kw} ({}))", lhs.sql, sub.sql),
                sql_type: SqlType::Bit,
                nullable: lhs.nullable,
            })
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = lower_expr(expr, ctx, scope)?;
            let lo = lower_comparison_operand(low, &v.sql_type, ctx, scope)?;
            let hi = lower_comparison_operand(high, &v.sql_type, ctx, scope)?;
            let kw = if *negated { "NOT BETWEEN" } else { "BETWEEN" };
            let sql = if v.sql_type.is_decimal() {
                if *negated {
                    format!(
                        "(tsql_dec_cmp({}, {}) < 0 OR tsql_dec_cmp({}, {}) > 0)",
                        v.sql, lo.sql, v.sql, hi.sql
                    )
                } else {
                    format!(
                        "(tsql_dec_cmp({}, {}) >= 0 AND tsql_dec_cmp({}, {}) <= 0)",
                        v.sql, lo.sql, v.sql, hi.sql
                    )
                }
            } else if v.sql_type.is_string() {
                let coll = infer_expr_collation(expr, ctx)
                    .filter(|c| !c.eq_ignore_ascii_case("SQL_Latin1_General_CP1_CI_AS"))
                    .unwrap_or_else(|| "SQL_Latin1_General_CP1_CI_AS".to_string());
                format!(
                    "(({}) {kw} ({}) AND ({}) COLLATE {coll})",
                    v.sql, lo.sql, hi.sql
                )
            } else {
                format!("(({}) {kw} ({}) AND ({}))", v.sql, lo.sql, hi.sql)
            };
            Ok(BoundExpr {
                sql,
                sql_type: SqlType::Bit,
                nullable: v.nullable || lo.nullable || hi.nullable,
            })
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => {
            let lhs = lower_expr(expr, ctx, scope)?;
            let pat = lower_expr(pattern, ctx, scope)?;
            let eq_val = if *negated { "0" } else { "1" };
            let coll_opt = infer_expr_collation(expr, ctx).or_else(|| infer_expr_collation(pattern, ctx));
            let is_cs = coll_opt
                .as_deref()
                .map(|c| {
                    let up = c.to_ascii_uppercase();
                    up.contains("_CS_") || up.ends_with("_BIN") || up.ends_with("_BIN2")
                })
                .unwrap_or(false);
            let call = if is_cs {
                let esc_sql = if let Some(e) = escape {
                    lower_expr(e, ctx, scope)?.sql
                } else {
                    "NULL".into()
                };
                format!("tsql_like_collated({}, {}, {esc_sql}, 1)", lhs.sql, pat.sql)
            } else if let Some(e) = escape {
                let be = lower_expr(e, ctx, scope)?;
                format!("tsql_like({}, {}, {})", lhs.sql, pat.sql, be.sql)
            } else {
                format!("tsql_like({}, {})", lhs.sql, pat.sql)
            };
            Ok(BoundExpr {
                sql: format!("({call} = {eq_val})"),
                sql_type: SqlType::Bit,
                nullable: lhs.nullable || pat.nullable,
            })
        }
        Expr::QuantifiedCompare {
            left,
            op,
            quantifier,
            subquery,
        } => {
            let lhs = lower_expr(left, ctx, scope)?;
            let sub = lower_correlated_subquery(subquery, ctx, scope)?;
            let sym = match op {
                BinaryOp::Eq => "=",
                BinaryOp::Neq => "<>",
                BinaryOp::Lt => "<",
                BinaryOp::Le => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::Ge => ">=",
                _ => "=",
            };
            let rhs_col = sub
                .columns
                .first()
                .map(|c| sqlite_ident(&c.name))
                .unwrap_or_else(|| "1".to_string());
            let cmp = if lhs.sql_type.is_decimal() {
                format!("(tsql_dec_cmp(({}), __q.{rhs_col}) {sym} 0)", lhs.sql)
            } else if lhs.sql_type.is_string() {
                format!(
                    "(({}) {sym} __q.{rhs_col} COLLATE SQL_Latin1_General_CP1_CI_AS)",
                    lhs.sql
                )
            } else {
                format!("(({}) {sym} __q.{rhs_col})", lhs.sql)
            };
            let sql = match quantifier {
                Quantifier::All => format!(
                    "(CASE \
                        WHEN EXISTS (SELECT 1 FROM ({}) AS __q WHERE NOT {cmp}) THEN 0 \
                        WHEN EXISTS (SELECT 1 FROM ({}) AS __q WHERE {cmp} IS NULL) THEN NULL \
                        ELSE 1 END)",
                    sub.sql, sub.sql
                ),
                Quantifier::Any => format!(
                    "(CASE \
                        WHEN EXISTS (SELECT 1 FROM ({}) AS __q WHERE {cmp}) THEN 1 \
                        WHEN EXISTS (SELECT 1 FROM ({}) AS __q WHERE {cmp} IS NULL) THEN NULL \
                        ELSE 0 END)",
                    sub.sql, sub.sql
                ),
            };
            Ok(BoundExpr {
                sql,
                sql_type: SqlType::Bit,
                nullable: true,
            })
        }
        Expr::Exists { subquery, negated } => {
            let sub = lower_correlated_subquery(subquery, ctx, scope)?;
            let kw = if *negated { "NOT EXISTS" } else { "EXISTS" };
            Ok(BoundExpr {
                sql: format!("({kw} ({}))", sub.sql),
                sql_type: SqlType::Bit,
                nullable: false,
            })
        }
        Expr::Subquery(sq) => {
            if let Some(fx) = &sq.for_xml {
                ctx.last_subquery_is_raw_json = false;
                return crate::binder::lower_for_xml_scalar(sq, fx, ctx, scope);
            }
            if let Some(fj) = &sq.for_json {
                let res = crate::binder::lower_for_json_scalar(sq, fj, ctx, scope)?;
                ctx.last_subquery_is_raw_json = !fj.without_array_wrapper;
                return Ok(res);
            }
            let sub = lower_correlated_subquery(sq, ctx, scope)?;
            ctx.last_subquery_is_raw_json =
                sub.columns.len() == 1 && sub.col_is_raw_json.first().copied().unwrap_or(false);
            let ty = sub
                .columns
                .first()
                .map(|c| c.sql_type.clone())
                .unwrap_or(SqlType::Null);
            Ok(BoundExpr {
                sql: format!("({})", sub.sql),
                sql_type: ty,
                nullable: true,
            })
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            let mut parts = vec!["CASE".to_string()];
            let mut op_ty_opt: Option<SqlType> = None;
            if let Some(op) = operand {
                let bop = lower_expr(op, ctx, scope)?;
                op_ty_opt = Some(bop.sql_type.clone());
                parts.push(bop.sql);
            }
            let mut res_ty = SqlType::Null;
            for (w, t) in when_clauses {
                let bw = if let Some(ref op_ty) = op_ty_opt {
                    lower_comparison_operand(w, op_ty, ctx, scope)?
                } else {
                    lower_expr(w, ctx, scope)?
                };
                let bt = lower_expr(t, ctx, scope)?;
                res_ty = widen_branch_type(res_ty, &bt.sql_type);
                parts.push(format!("WHEN {} THEN {}", bw.sql, bt.sql));
            }
            if let Some(el) = else_clause {
                let bel = lower_expr(el, ctx, scope)?;
                res_ty = widen_branch_type(res_ty, &bel.sql_type);
                parts.push(format!("ELSE {}", bel.sql));
            }
            parts.push("END".into());
            Ok(BoundExpr {
                sql: parts.join(" "),
                sql_type: res_ty,
                nullable: true,
            })
        }
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => {
            let (eff_sql_type, _) = pockettsql_catalog::resolve_sql_type_alias(ctx.conn, sql_type)?;
            let sql_type = &eff_sql_type;
            let inner = lower_expr(expr, ctx, scope)?;
            if *sql_type == SqlType::SqlVariant {
                let src_spec = ctx.push_param(SqlValue::String(inner.sql_type.serialize_spec()));
                return Ok(BoundExpr {
                    sql: format!("tsql_variant_pack(?{src_spec}, {})", inner.sql),
                    sql_type: SqlType::SqlVariant,
                    nullable: inner.nullable,
                });
            }
            if matches!(inner.sql_type, SqlType::VarBinary(_) | SqlType::Binary(_)) {
                match sql_type {
                    SqlType::NVarChar(_) | SqlType::NChar(_) => {
                        return Ok(BoundExpr {
                            sql: format!("tsql_bytes_to_nvarchar({})", inner.sql),
                            sql_type: sql_type.clone(),
                            nullable: inner.nullable,
                        });
                    }
                    SqlType::VarChar(_) | SqlType::Char(_) => {
                        return Ok(BoundExpr {
                            sql: format!("tsql_bytes_to_varchar({})", inner.sql),
                            sql_type: sql_type.clone(),
                            nullable: inner.nullable,
                        });
                    }
                    _ => {}
                }
            }
            let inner_sql = if inner.sql_type == SqlType::SqlVariant {
                format!("tsql_variant_unwrap({})", inner.sql)
            } else {
                inner.sql
            };
            let spec_idx = ctx.push_param(SqlValue::String(sql_type.serialize_spec()));
            let try_flag = if *is_try { 1 } else { 0 };
            Ok(BoundExpr {
                sql: format!("tsql_convert(?{spec_idx}, {inner_sql}, 0, {try_flag})"),
                sql_type: sql_type.clone(),
                nullable: inner.nullable || *is_try,
            })
        }
        Expr::Convert {
            sql_type,
            expr,
            style,
            is_try,
        } => {
            let (eff_sql_type, _) = pockettsql_catalog::resolve_sql_type_alias(ctx.conn, sql_type)?;
            let sql_type = &eff_sql_type;
            let inner = lower_expr(expr, ctx, scope)?;
            if *sql_type == SqlType::SqlVariant {
                let src_spec = ctx.push_param(SqlValue::String(inner.sql_type.serialize_spec()));
                return Ok(BoundExpr {
                    sql: format!("tsql_variant_pack(?{src_spec}, {})", inner.sql),
                    sql_type: SqlType::SqlVariant,
                    nullable: inner.nullable,
                });
            }
            let is_style_zero = match style {
                None => true,
                Some(e) => matches!(e.as_ref(), Expr::Int(s) if s == "0"),
            };
            if is_style_zero && matches!(inner.sql_type, SqlType::VarBinary(_) | SqlType::Binary(_)) {
                match sql_type {
                    SqlType::NVarChar(_) | SqlType::NChar(_) => {
                        return Ok(BoundExpr {
                            sql: format!("tsql_bytes_to_nvarchar({})", inner.sql),
                            sql_type: sql_type.clone(),
                            nullable: inner.nullable,
                        });
                    }
                    SqlType::VarChar(_) | SqlType::Char(_) => {
                        return Ok(BoundExpr {
                            sql: format!("tsql_bytes_to_varchar({})", inner.sql),
                            sql_type: sql_type.clone(),
                            nullable: inner.nullable,
                        });
                    }
                    _ => {}
                }
            }
            let inner_sql = if inner.sql_type == SqlType::SqlVariant {
                format!("tsql_variant_unwrap({})", inner.sql)
            } else {
                inner.sql
            };
            let style_sql = match style {
                Some(s) => lower_expr(s, ctx, scope)?.sql,
                None => "0".into(),
            };
            let spec_idx = ctx.push_param(SqlValue::String(sql_type.serialize_spec()));
            let try_flag = if *is_try { 1 } else { 0 };
            Ok(BoundExpr {
                sql: format!(
                    "tsql_convert(?{spec_idx}, {inner_sql}, {style_sql}, {try_flag})"
                ),
                sql_type: sql_type.clone(),
                nullable: inner.nullable || *is_try,
            })
        }
        Expr::FunctionCall {
            name,
            distinct,
            args,
            within_group,
            over,
            ignore_nulls,
        } => lower_function_call(
            name,
            *distinct,
            args,
            within_group.as_deref(),
            over.as_ref(),
            *ignore_nulls,
            ctx,
            scope,
        ),
        Expr::MethodCall {
            target,
            method,
            args,
        } => {
            let target_be = lower_expr(target, ctx, scope)?;
            lower_method_call(target_be, method, args, ctx, scope)
        }
        Expr::StaticMethodCall {
            type_name,
            method,
            args,
        } => lower_static_method_call(type_name, method, args, ctx, scope),
        Expr::DollarAction => Ok(BoundExpr {
            sql: "'$action'".into(),
            sql_type: SqlType::NVarChar(Some(10)),
            nullable: false,
        }),
        Expr::Default => Ok(BoundExpr {
            sql: "NULL".into(),
            sql_type: SqlType::Null,
            nullable: true,
        }),
        Expr::NextValueFor(obj) => {
            let schema_idx = ctx.push_param(SqlValue::String(
                obj.schema_name().unwrap_or(ctx.default_schema).to_string(),
            ));
            let name_idx = ctx.push_param(SqlValue::String(obj.table_name().to_string()));
            Ok(BoundExpr {
                sql: format!("tsql_next_seq(?{schema_idx}, ?{name_idx})"),
                sql_type: SqlType::BigInt,
                nullable: false,
            })
        }
        Expr::Collate { expr, collation } => {
            let be = lower_expr(expr, ctx, scope)?;
            let canon = pockettsql_types::canonical_collation_name(collation).ok_or_else(|| {
                SqlError::new(448, 16, 1, format!("Invalid collation '{collation}'."))
            })?;
            Ok(BoundExpr {
                sql: format!("({} COLLATE {canon})", be.sql),
                sql_type: be.sql_type,
                nullable: be.nullable,
            })
        }
        Expr::AtTimeZone { expr, tz } => {
            let inner = lower_expr(expr, ctx, scope)?;
            let tz_be = lower_expr(tz, ctx, scope)?;
            let is_dto = i32::from(matches!(inner.sql_type, SqlType::DateTimeOffset(_)));
            Ok(BoundExpr {
                sql: format!("tsql_at_time_zone({}, {}, {is_dto})", inner.sql, tz_be.sql),
                sql_type: SqlType::DateTimeOffset(7),
                nullable: inner.nullable || tz_be.nullable,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn lower_function_call(
    name: &ObjectName,
    distinct: bool,
    args: &[FunctionArg],
    within_group: Option<&[pockettsql_parser::OrderByExpr]>,
    over: Option<&pockettsql_parser::WindowSpec>,
    ignore_nulls: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let fn_upper = name.table_name().to_ascii_uppercase();

    // Special datepart first-arg handling for DATEADD / DATEDIFF / DATEPART / DATETRUNC / DATENAME / DATE_BUCKET
    if fn_upper == "DATE_BUCKET" && !args.is_empty() {
        if ctx.vars.compat_level() < 160 {
            return Err(SqlError::new(
                195,
                15,
                10,
                "'DATE_BUCKET' is not a recognized built-in function name.",
            ));
        }
        if args.len() < 3 {
            return Err(SqlError::syntax("DATE_BUCKET requires at least 3 arguments.", 1));
        }
        let part_str = match &args[0] {
            FunctionArg::Expr(Expr::Ident(s)) => s.clone(),
            FunctionArg::Expr(Expr::String { value, .. }) => value.clone(),
            _ => return Err(SqlError::syntax("Invalid datepart argument.", 1)),
        };
        let p_idx = ctx.push_param(SqlValue::String(part_str));
        let b_num = lower_expr(
            match &args[1] {
                FunctionArg::Expr(e) => e,
                FunctionArg::Star => return Err(SqlError::syntax("Invalid DATE_BUCKET argument.", 1)),
            },
            ctx,
            scope,
        )?;
        let b_date = lower_expr(
            match &args[2] {
                FunctionArg::Expr(e) => e,
                FunctionArg::Star => return Err(SqlError::syntax("Invalid DATE_BUCKET argument.", 1)),
            },
            ctx,
            scope,
        )?;
        let mut db_args = vec![format!("?{p_idx}"), b_num.sql, b_date.sql];
        let mut ty = b_date.sql_type;
        if let Some(FunctionArg::Expr(orig_e)) = args.get(3) {
            let b_orig = lower_expr(orig_e, ctx, scope)?;
            if matches!(b_orig.sql_type, SqlType::DateTime2(_) | SqlType::DateTime | SqlType::SmallDateTime) {
                ty = b_orig.sql_type;
            }
            db_args.push(b_orig.sql);
        }
        if !matches!(ty, SqlType::Date | SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_)) {
            ty = SqlType::DateTime2(3);
        }
        return Ok(BoundExpr {
            sql: format!("tsql_date_bucket({})", db_args.join(", ")),
            sql_type: ty,
            nullable: true,
        });
    }

    if matches!(
        fn_upper.as_str(),
        "DATEADD" | "DATEDIFF" | "DATEDIFF_BIG" | "DATEPART" | "DATETRUNC" | "DATENAME"
    ) && !args.is_empty()
    {
        let part_str = match &args[0] {
            FunctionArg::Expr(Expr::Ident(s)) => s.clone(),
            FunctionArg::Expr(Expr::String { value, .. }) => value.clone(),
            _ => return Err(SqlError::syntax("Invalid datepart argument.", 1)),
        };
        let part_idx = ctx.push_param(SqlValue::String(part_str));
        let mut lowered_args = vec![format!("?{part_idx}")];
        let mut arg_types = Vec::new();
        for arg in &args[1..] {
            match arg {
                FunctionArg::Expr(e) => {
                    let b = lower_expr(e, ctx, scope)?;
                    arg_types.push(b.sql_type.clone());
                    lowered_args.push(b.sql);
                }
                FunctionArg::Star => lowered_args.push("*".into()),
            }
        }
        if fn_upper == "DATETRUNC" {
            let type_tag = match arg_types.last() {
                Some(SqlType::Date) => "date",
                Some(SqlType::Time(_)) => "time",
                Some(SqlType::SmallDateTime) => "smalldatetime",
                Some(SqlType::DateTime) => "datetime",
                Some(SqlType::DateTimeOffset(_)) => "datetimeoffset",
                _ => "datetime2",
            };
            let tag_idx = ctx.push_param(SqlValue::String(type_tag.to_string()));
            lowered_args.push(format!("?{tag_idx}"));
        }
        let sql_fn = match fn_upper.as_str() {
            "DATEADD" => "tsql_dateadd",
            "DATEDIFF" => "tsql_datediff",
            "DATEDIFF_BIG" => "tsql_datediff_big",
            "DATETRUNC" => "tsql_datetrunc",
            "DATENAME" => "tsql_datename",
            _ => "tsql_datepart",
        };
        let ty = match fn_upper.as_str() {
            "DATETRUNC" => match arg_types.last() {
                Some(
                    dt_ty @ (SqlType::Date
                    | SqlType::Time(_)
                    | SqlType::SmallDateTime
                    | SqlType::DateTime
                    | SqlType::DateTime2(_)
                    | SqlType::DateTimeOffset(_)),
                ) => dt_ty.clone(),
                _ => SqlType::DateTime2(3),
            },
            "DATEADD" => {
                if matches!(arg_types.last(), Some(SqlType::Date)) {
                    SqlType::Date
                } else {
                    SqlType::DateTime2(3)
                }
            }
            "DATEDIFF_BIG" => SqlType::BigInt,
            "DATENAME" => SqlType::NVarChar(Some(64)),
            _ => SqlType::Int,
        };
        return Ok(BoundExpr {
            sql: format!("{sql_fn}({})", lowered_args.join(", ")),
            sql_type: ty,
            nullable: true,
        });
    }

    // Special OBJECT_ID(N'dbo.Users' [, N'U'])
    if fn_upper == "OBJECT_ID" && (args.len() == 1 || args.len() == 2)
        && let FunctionArg::Expr(e) = &args[0] {
            if let Expr::String { value, .. } = e {
                let raw = value.trim();
                let clean = raw
                    .strip_prefix("tempdb..")
                    .or_else(|| raw.strip_prefix("tempdb.dbo."))
                    .unwrap_or(raw)
                    .trim_matches(|c| c == '[' || c == ']');
                if clean.starts_with('#') {
                    let id_val = ctx
                        .vars
                        .find_temp_table(clean)
                        .map(|t| SqlValue::Int(t.object_id as i32))
                        .unwrap_or(SqlValue::Null);
                    let idx = ctx.push_param(id_val);
                    return Ok(BoundExpr {
                        sql: format!("?{idx}"),
                        sql_type: SqlType::Int,
                        nullable: true,
                    });
                }
            }
            let be = lower_expr(e, ctx, scope)?;
            let type_filter = if args.len() == 2
                && let FunctionArg::Expr(te) = &args[1]
            {
                let bte = lower_expr(te, ctx, scope)?;
                Some(bte.sql)
            } else {
                None
            };
            let norm_name = format!("REPLACE(REPLACE(TRIM(({})), '[', ''), ']', '')", be.sql);
            let sql = if let Some(tf) = type_filter {
                format!(
                    "COALESCE((SELECT t.object_id FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE ((s.name || '.' || t.name) = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS OR t.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS) AND ('U' = ({1}) COLLATE SQL_Latin1_General_CP1_CI_AS) LIMIT 1), (SELECT m.object_id FROM __sys_modules m JOIN __sys_schemas s ON s.schema_id = m.schema_id WHERE ((s.name || '.' || m.name) = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS OR m.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS) AND m.object_type = ({1}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1))",
                    norm_name, tf
                )
            } else {
                format!(
                    "COALESCE((SELECT t.object_id FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE (s.name || '.' || t.name) = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS OR t.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), (SELECT m.object_id FROM __sys_modules m JOIN __sys_schemas s ON s.schema_id = m.schema_id WHERE (s.name || '.' || m.name) = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS OR m.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1))",
                    norm_name
                )
            };
            return Ok(BoundExpr {
                sql,
                sql_type: SqlType::Int,
                nullable: true,
            });
        }

    // Check user-defined scalar function ("FN") before lowering args so DEFAULT args work
    {
        let schema = name.schema_name().unwrap_or(ctx.default_schema);
        let tbl = name.table_name();
        let udf_opt = ctx.find_module_cached(schema, tbl, Some("FN"))?.or_else(|| {
            if name.schema_name().is_none() {
                ctx.find_module_cached("dbo", tbl, Some("FN")).ok().flatten()
            } else {
                None
            }
        });
        if let Some(m) = udf_opt
            && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
            && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
            && let FunctionKind::Scalar { return_type, body } = &cf.kind
        {
            let mut subst: HashMap<String, Expr> = HashMap::new();
            for (i, p) in cf.params.iter().enumerate() {
                let explicit = args.get(i).and_then(|a| match a {
                    FunctionArg::Expr(Expr::Default) => None,
                    FunctionArg::Expr(Expr::Ident(s)) if s.eq_ignore_ascii_case("DEFAULT") => None,
                    FunctionArg::Expr(e) => Some(e.clone()),
                    FunctionArg::Star => None,
                });
                let arg_expr = explicit
                    .or_else(|| p.default.clone())
                    .unwrap_or(Expr::Null);
                subst.insert(p.name.to_ascii_lowercase(), arg_expr);
            }
            if let Some(ret_e) = extract_scalar_udf_return(body, &mut subst) {
                let mut be = lower_expr(&ret_e, ctx, scope)?;
                be.sql_type = return_type.clone();
                return Ok(be);
            }
            let mut sql_args = Vec::with_capacity(cf.params.len() + 2);
            let s_idx = ctx.push_param(SqlValue::String(m.schema_name.clone()));
            let n_idx = ctx.push_param(SqlValue::String(m.name.clone()));
            sql_args.push(format!("?{s_idx}"));
            sql_args.push(format!("?{n_idx}"));
            for (i, p) in cf.params.iter().enumerate() {
                let explicit = args.get(i).and_then(|a| match a {
                    FunctionArg::Expr(Expr::Default) => None,
                    FunctionArg::Expr(Expr::Ident(s)) if s.eq_ignore_ascii_case("DEFAULT") => None,
                    FunctionArg::Expr(e) => Some(e.clone()),
                    FunctionArg::Star => None,
                });
                if let Some(arg_e) = explicit {
                    sql_args.push(lower_expr(&arg_e, ctx, scope)?.sql);
                } else if let Some(def_e) = &p.default {
                    sql_args.push(lower_expr(def_e, ctx, scope)?.sql);
                } else {
                    sql_args.push("NULL".into());
                }
            }
            return Ok(BoundExpr {
                sql: format!("tsql_eval_scalar_udf({})", sql_args.join(", ")),
                sql_type: return_type.clone(),
                nullable: true,
            });
        }
    }

    if fn_upper == "CONTAINS" || fn_upper == "FREETEXT" {
        return lower_fulltext_predicate(&fn_upper, args, ctx, scope);
    }
    if name.parts.len() == 2 && name.parts[0].eq_ignore_ascii_case("$PARTITION") {
        let val_e = match args.first() {
            Some(FunctionArg::Expr(e)) => lower_expr(e, ctx, scope)?,
            _ => return Err(SqlError::syntax("$PARTITION requires 1 argument.", 1)),
        };
        let pf_idx = ctx.push_param(SqlValue::String(name.parts[1].clone()));
        return Ok(BoundExpr {
            sql: format!(
                "COALESCE((SELECT CASE WHEN pf.boundary_value_on_right = 1 \
                    THEN (SELECT COUNT(*) + 1 FROM __sys_partition_range_values rv WHERE rv.function_id = pf.function_id AND (({v}) IS NOT NULL AND ((rv.value_num IS NOT NULL AND CAST(({v}) AS REAL) >= rv.value_num) OR (rv.value_num IS NULL AND ({v}) >= rv.value_text COLLATE SQL_Latin1_General_CP1_CI_AS)))) \
                    ELSE (SELECT COUNT(*) + 1 FROM __sys_partition_range_values rv WHERE rv.function_id = pf.function_id AND (({v}) IS NOT NULL AND ((rv.value_num IS NOT NULL AND CAST(({v}) AS REAL) > rv.value_num) OR (rv.value_num IS NULL AND ({v}) > rv.value_text COLLATE SQL_Latin1_General_CP1_CI_AS)))) \
                    END FROM __sys_partition_functions pf WHERE pf.name = ?{pf_idx} COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1)",
                v = val_e.sql
            ),
            sql_type: SqlType::Int,
            nullable: false,
        });
    }

    // Fallback: `col.method(args)` or `t.col.method(args)` parsed as FunctionCall
    if name.parts.len() >= 2 && is_known_type_method(&fn_upper) {
        let mut col_parts = name.parts[..name.parts.len() - 1].to_vec();
        let target_expr = if col_parts.len() == 1 {
            Expr::Ident(col_parts.remove(0))
        } else {
            Expr::CompoundIdent(col_parts)
        };
        if let Ok(target_be) = lower_expr(&target_expr, ctx, scope) {
            let arg_exprs: Vec<Expr> = args
                .iter()
                .filter_map(|a| match a {
                    FunctionArg::Expr(e) => Some(e.clone()),
                    FunctionArg::Star => None,
                })
                .collect();
            return lower_method_call(target_be, name.table_name(), &arg_exprs, ctx, scope);
        }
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
                return Err(SqlError::syntax(
                    "UPDATE() expects a column identifier.",
                    1,
                ));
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
    let mut arg_is_raw = Vec::with_capacity(args.len());
    for a in args {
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
                ctx.last_subquery_is_raw_json = false;
                let be = lower_expr(e, ctx, scope)?;
                arg_is_raw.push(crate::binder::expr_is_raw_json_in_ctx(e, ctx));
                arg_sqls.push(be.sql);
                arg_types.push(be.sql_type);
            }
        }
    }

    let distinct_prefix = if distinct { "DISTINCT " } else { "" };

    if matches!(
        fn_upper.as_str(),
        "PERCENTILE_CONT" | "PERCENTILE_DISC" | "APPROX_PERCENTILE_CONT" | "APPROX_PERCENTILE_DISC"
    ) {
        let wg = within_group.ok_or_else(|| {
            SqlError::syntax(
                format!("{fn_upper} requires a WITHIN GROUP (ORDER BY ...) clause."),
                1,
            )
        })?;
        let first_ob = wg.first().ok_or_else(|| {
            SqlError::syntax(format!("{fn_upper} requires ORDER BY expression."), 1)
        })?;
        let p_sql = arg_sqls.first().ok_or_else(|| {
            SqlError::syntax(format!("{fn_upper} requires a percentile argument."), 1)
        })?;
        let val_be = lower_expr(&first_ob.expr, ctx, scope)?;
        let is_desc = i32::from(!first_ob.asc);
        let is_cont = i32::from(fn_upper.ends_with("_CONT"));
        let agg_expr = format!("json_group_array({})", val_be.sql);
        let over_clause = if let Some(w) = over {
            let resolved_w = if let Some(ref_name) = &w.window_ref {
                ctx.window_defs
                    .get(&ref_name.to_ascii_lowercase())
                    .cloned()
                    .unwrap_or_else(|| w.clone())
            } else {
                w.clone()
            };
            let mut parts = Vec::new();
            if !resolved_w.partition_by.is_empty() {
                let mut ps = Vec::new();
                for p in &resolved_w.partition_by {
                    ps.push(lower_expr(p, ctx, scope)?.sql);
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
        return Ok(BoundExpr {
            sql: format!("tsql_percentile_eval({agg_expr}{over_clause}, {p_sql}, {is_desc}, {is_cont})"),
            sql_type: ret_ty,
            nullable: true,
        });
    }

    let mut base = match fn_upper.as_str() {
        "GETDATE" => BoundExpr {
            sql: "tsql_getdate()".into(),
            sql_type: SqlType::DateTime2(3),
            nullable: false,
        },
        "GETUTCDATE" => BoundExpr {
            sql: "tsql_getutcdate()".into(),
            sql_type: SqlType::DateTime2(3),
            nullable: false,
        },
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
            let (sql_fn, ty) = match fn_upper.as_str() {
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
        "SYSDATETIME" => BoundExpr {
            sql: "tsql_getdate()".into(),
            sql_type: SqlType::DateTime2(7),
            nullable: false,
        },
        "SYSUTCDATETIME" => BoundExpr {
            sql: "tsql_getutcdate()".into(),
            sql_type: SqlType::DateTime2(7),
            nullable: false,
        },
        "SYSDATETIMEOFFSET" => BoundExpr {
            sql: "tsql_sysdatetimeoffset()".into(),
            sql_type: SqlType::DateTimeOffset(7),
            nullable: false,
        },
        "SWITCHOFFSET" => BoundExpr {
            sql: format!("tsql_switchoffset({})", arg_sqls.join(", ")),
            sql_type: SqlType::DateTimeOffset(7),
            nullable: true,
        },
        "TODATETIMEOFFSET" => BoundExpr {
            sql: format!("tsql_todatetimeoffset({})", arg_sqls.join(", ")),
            sql_type: SqlType::DateTimeOffset(7),
            nullable: true,
        },
        "NEWID" => BoundExpr {
            sql: "tsql_newid()".into(),
            sql_type: SqlType::UniqueIdentifier,
            nullable: false,
        },
        "DB_NAME" => {
            if let Some(arg0) = arg_sqls.first() {
                BoundExpr {
                    sql: format!("(SELECT name FROM __sys_databases_cache WHERE database_id = ({arg0}) LIMIT 1)"),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: true,
                }
            } else {
                BoundExpr {
                    sql: "tsql_db_name()".into(),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: false,
                }
            }
        }
        "DB_ID" => {
            if let Some(arg0) = arg_sqls.first() {
                BoundExpr {
                    sql: format!(
                        "(SELECT database_id FROM __sys_databases_cache WHERE name = ({arg0}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)"
                    ),
                    sql_type: SqlType::Int,
                    nullable: true,
                }
            } else {
                BoundExpr {
                    sql: "(SELECT database_id FROM __sys_databases_cache WHERE name = tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)".into(),
                    sql_type: SqlType::Int,
                    nullable: true,
                }
            }
        }
        "ORIGINAL_LOGIN" => BoundExpr {
            sql: "tsql_original_login()".into(),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: false,
        },
        "SUSER_SNAME" | "SUSER_NAME" => BoundExpr {
            sql: format!("tsql_suser_sname({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: !arg_sqls.is_empty(),
        },
        "SUSER_ID" => BoundExpr {
            sql: format!("tsql_suser_id({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "SUSER_SID" => BoundExpr {
            sql: format!("tsql_suser_sid({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarBinary(Some(85)),
            nullable: true,
        },
        "CONNECTIONPROPERTY" => BoundExpr {
            sql: format!("tsql_connectionproperty({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "SESSIONPROPERTY" => BoundExpr {
            sql: format!("tsql_sessionproperty({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "FULLTEXTSERVICEPROPERTY" => BoundExpr {
            sql: format!("tsql_fulltextserviceproperty({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "CURRENT_REQUEST_ID" => BoundExpr {
            sql: "tsql_current_request_id()".into(),
            sql_type: SqlType::SmallInt,
            nullable: false,
        },
        "CURRENT_TRANSACTION_ID" => BoundExpr {
            sql: "tsql_current_transaction_id()".into(),
            sql_type: SqlType::BigInt,
            nullable: false,
        },
        "MIN_ACTIVE_ROWVERSION" => BoundExpr {
            sql: "(SELECT tsql_rowversion_bytes(COALESCE(val, 0) + 1) FROM __sys_rowversion_seq WHERE id = 1)".into(),
            sql_type: SqlType::Binary(8),
            nullable: false,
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
            BoundExpr {
                sql: format!(
                    "(CASE WHEN EXISTS (SELECT 1 FROM __view_sys_stats vs WHERE vs.object_id = ({oid}) AND vs.stats_id = ({sid})) \
                     THEN COALESCE((SELECT updated_at FROM __sys_table_stats ts WHERE ts.object_id = ({oid}) LIMIT 1), \
                                   (SELECT modify_date FROM __sys_tables t WHERE t.object_id = ({oid}) LIMIT 1)) \
                     ELSE NULL END)"
                ),
                sql_type: SqlType::DateTime2(7),
                nullable: true,
            }
        }
        "SESSION_CONTEXT" => BoundExpr {
            sql: format!("tsql_session_context({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "CONTEXT_INFO" => BoundExpr {
            sql: "tsql_context_info()".into(),
            sql_type: SqlType::VarBinary(Some(128)),
            nullable: true,
        },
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
        "ERROR_NUMBER" => {
            let val = ctx
                .last_catch_error
                .as_ref()
                .map(|e| SqlValue::Int(e.number))
                .unwrap_or(SqlValue::Null);
            let idx = ctx.push_param(val);
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "ERROR_MESSAGE" => {
            let val = ctx
                .last_catch_error
                .as_ref()
                .map(|e| SqlValue::String(e.message.clone()))
                .unwrap_or(SqlValue::Null);
            let idx = ctx.push_param(val);
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::NVarChar(Some(4000)),
                nullable: true,
            }
        }
        "ERROR_SEVERITY" => {
            let val = ctx
                .last_catch_error
                .as_ref()
                .map(|e| SqlValue::Int(e.severity as i32))
                .unwrap_or(SqlValue::Null);
            let idx = ctx.push_param(val);
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "ERROR_STATE" => {
            let val = ctx
                .last_catch_error
                .as_ref()
                .map(|e| SqlValue::Int(e.state as i32))
                .unwrap_or(SqlValue::Null);
            let idx = ctx.push_param(val);
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "ERROR_PROCEDURE" => {
            let val = ctx
                .vars
                .last_catch_procedure()
                .map(|s| SqlValue::String(s.to_string()))
                .unwrap_or(SqlValue::Null);
            let idx = ctx.push_param(val);
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::NVarChar(Some(128)),
                nullable: true,
            }
        }
        "ERROR_LINE" => {
            let val = ctx
                .last_catch_error
                .as_ref()
                .map(|e| SqlValue::Int(e.line.max(1)))
                .unwrap_or(SqlValue::Null);
            let idx = ctx.push_param(val);
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "SQUARE" => BoundExpr {
            sql: format!("tsql_square({})", arg_sqls.join(", ")),
            sql_type: SqlType::Float,
            nullable: true,
        },
        "FORMATMESSAGE" if !arg_sqls.is_empty() => {
            let tmpl_expr = match arg_types.first() {
                Some(
                    SqlType::Int | SqlType::BigInt | SqlType::SmallInt | SqlType::TinyInt,
                ) => format!(
                    "(SELECT text FROM __view_sys_messages WHERE message_id = ({}) LIMIT 1)",
                    arg_sqls[0]
                ),
                Some(t) if t.is_string() => arg_sqls[0].clone(),
                _ => format!(
                    "(SELECT CASE WHEN typeof(__v) IN ('integer','real') THEN (SELECT text FROM __view_sys_messages WHERE message_id = CAST(__v AS INTEGER) LIMIT 1) ELSE __v END FROM (SELECT ({}) AS __v))",
                    arg_sqls[0]
                ),
            };
            let mut call_args = Vec::with_capacity(arg_sqls.len());
            call_args.push(tmpl_expr);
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
        "COL_NAME" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!(
                "(SELECT name FROM __sys_columns WHERE object_id = ({0}) AND column_id = ({1}) LIMIT 1)",
                arg_sqls[0], arg_sqls[1]
            ),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "INDEX_COL" if arg_sqls.len() >= 3 => BoundExpr {
            sql: format!(
                "(SELECT c.name FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id JOIN __sys_index_columns ic ON ic.object_id = t.object_id JOIN __sys_columns c ON c.object_id = t.object_id AND c.column_id = ic.column_id WHERE ((s.name || '.' || t.name) = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS OR t.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS) AND ic.index_id = ({1}) AND ic.key_ordinal = ({2}) AND ic.is_included_column = 0 LIMIT 1)",
                arg_sqls[0], arg_sqls[1], arg_sqls[2]
            ),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "APPLOCK_MODE" if arg_sqls.len() >= 3 => BoundExpr {
            sql: format!(
                "tsql_applock_mode({}, {}, {})",
                arg_sqls[0], arg_sqls[1], arg_sqls[2]
            ),
            sql_type: SqlType::NVarChar(Some(32)),
            nullable: true,
        },
        "APPLOCK_TEST" if arg_sqls.len() >= 4 => BoundExpr {
            sql: format!(
                "tsql_applock_test({}, {}, {}, {})",
                arg_sqls[0], arg_sqls[1], arg_sqls[2], arg_sqls[3]
            ),
            sql_type: SqlType::SmallInt,
            nullable: true,
        },
        "CRYPT_GEN_RANDOM" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!("tsql_crypt_gen_random({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarBinary(Some(8000)),
            nullable: true,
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
        "ENCRYPTBYKEY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_encryptbykey({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarBinary(Some(8000)),
            nullable: true,
        },
        "DECRYPTBYKEY" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!("tsql_decryptbykey({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarBinary(Some(8000)),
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
        "EVENTDATA" => BoundExpr {
            sql: "tsql_eventdata()".into(),
            sql_type: SqlType::Xml,
            nullable: true,
        },
        "TRIGGER_NESTLEVEL" => BoundExpr {
            sql: format!("tsql_trigger_nestlevel({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "CURSOR_STATUS" => BoundExpr {
            sql: format!("tsql_cursor_status({})", arg_sqls.join(", ")),
            sql_type: SqlType::SmallInt,
            nullable: true,
        },
        "ISNULL" => {
            let first_ty = arg_types.first().cloned().unwrap_or(SqlType::Null);
            let raw_coalesce = format!("COALESCE({})", arg_sqls.join(", "));
            let sql = if matches!(
                first_ty,
                SqlType::Char(_)
                    | SqlType::VarChar(Some(_))
                    | SqlType::NChar(_)
                    | SqlType::NVarChar(Some(_))
                    | SqlType::Binary(_)
                    | SqlType::VarBinary(_)
            ) {
                let spec_idx = ctx.push_param(SqlValue::String(first_ty.serialize_spec()));
                format!("tsql_convert(?{spec_idx}, {raw_coalesce}, 0, 0)")
            } else {
                raw_coalesce
            };
            BoundExpr {
                sql,
                sql_type: first_ty,
                nullable: arg_types.get(1).is_none(),
            }
        }
        "COALESCE" => {
            let mut ty = SqlType::Null;
            for at in &arg_types {
                ty = widen_branch_type(ty, at);
            }
            BoundExpr {
                sql: format!("COALESCE({})", arg_sqls.join(", ")),
                sql_type: ty,
                nullable: true,
            }
        }
        "IIF" if arg_sqls.len() >= 3 => {
            let mut ty = SqlType::Null;
            if let Some(t1) = arg_types.get(1) {
                ty = widen_branch_type(ty, t1);
            }
            if let Some(t2) = arg_types.get(2) {
                ty = widen_branch_type(ty, t2);
            }
            BoundExpr {
                sql: format!(
                    "(CASE WHEN ({}) THEN ({}) ELSE ({}) END)",
                    arg_sqls[0], arg_sqls[1], arg_sqls[2]
                ),
                sql_type: ty,
                nullable: true,
            }
        }
        "CHOOSE" => BoundExpr {
            sql: format!("tsql_choose({})", arg_sqls.join(", ")),
            sql_type: arg_types.get(1).cloned().unwrap_or(SqlType::Null),
            nullable: true,
        },
        "LEN" => BoundExpr {
            sql: format!("tsql_len({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "DATALENGTH" => {
            let fn_name = if matches!(
                arg_types.first(),
                Some(SqlType::VarChar(_) | SqlType::Char(_))
            ) {
                "tsql_datalength_ansi"
            } else {
                "tsql_datalength"
            };
            BoundExpr {
                sql: format!("{fn_name}({})", arg_sqls.join(", ")),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "LEFT" => BoundExpr {
            sql: format!("tsql_left({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "RIGHT" => BoundExpr {
            sql: format!("tsql_right({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "CHARINDEX" => BoundExpr {
            sql: format!("tsql_charindex({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "PATINDEX" => BoundExpr {
            sql: format!("tsql_patindex({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "STUFF" => BoundExpr {
            sql: format!("tsql_stuff({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "REPLICATE" => BoundExpr {
            sql: format!("tsql_replicate({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "SPACE" => BoundExpr {
            sql: format!("tsql_space({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarChar(None),
            nullable: true,
        },
        "REVERSE" => BoundExpr {
            sql: format!("tsql_reverse({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "CONCAT" => BoundExpr {
            sql: format!("tsql_concat({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: false,
        },
        "SUBSTRING" => {
            if args.len() == 2 && ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(
                    174,
                    15,
                    1,
                    "The substring function requires 3 argument(s).",
                ));
            }
            BoundExpr {
                sql: format!("tsql_substring({})", arg_sqls.join(", ")),
                sql_type: SqlType::NVarChar(None),
                nullable: true,
            }
        }
        "REPLACE" => BoundExpr {
            sql: format!("tsql_replace_ci({})", arg_sqls.join(", ")),
            sql_type: arg_types
                .first()
                .cloned()
                .unwrap_or(SqlType::NVarChar(None)),
            nullable: true,
        },
        "TRANSLATE" => BoundExpr {
            sql: format!("tsql_translate({})", arg_sqls.join(", ")),
            sql_type: arg_types
                .first()
                .cloned()
                .unwrap_or(SqlType::NVarChar(None)),
            nullable: true,
        },
        "QUOTENAME" => BoundExpr {
            sql: format!("tsql_quotename({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(258)),
            nullable: true,
        },
        "PARSENAME" => BoundExpr {
            sql: format!("tsql_parsename({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "ASCII" => BoundExpr {
            sql: format!("tsql_ascii({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "UNICODE" => BoundExpr {
            sql: format!("tsql_unicode({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "CHAR" => BoundExpr {
            sql: format!("tsql_char({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarChar(Some(1)),
            nullable: true,
        },
        "NCHAR" => BoundExpr {
            sql: format!("tsql_nchar({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(1)),
            nullable: true,
        },
        "CHANGE_TRACKING_CURRENT_VERSION" => BoundExpr {
            sql: "(SELECT CASE WHEN enabled = 1 THEN current_version ELSE NULL END FROM __sys_ct_state WHERE id = 1)".into(),
            sql_type: SqlType::BigInt,
            nullable: true,
        },
        "CHANGE_TRACKING_MIN_VALID_VERSION" => {
            let oid_sql = arg_sqls.first().map(String::as_str).unwrap_or("0");
            BoundExpr {
                sql: format!("(SELECT min_valid_version FROM __sys_ct_tables WHERE object_id = ({oid_sql}))"),
                sql_type: SqlType::BigInt,
                nullable: true,
            }
        }
        "FN_CDC_GET_MIN_LSN" => {
            let ci_sql = arg_sqls.first().map(String::as_str).unwrap_or("''");
            BoundExpr {
                sql: format!(
                    "COALESCE((SELECT start_lsn FROM __sys_cdc_tables WHERE capture_instance = ({ci_sql}) COLLATE SQL_Latin1_General_CP1_CI_AS), tsql_cdc_lsn(0))"
                ),
                sql_type: SqlType::Binary(10),
                nullable: false,
            }
        }
        "FN_CDC_GET_MAX_LSN" => BoundExpr {
            sql: "tsql_cdc_lsn(COALESCE((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1), 0))".into(),
            sql_type: SqlType::Binary(10),
            nullable: false,
        },
        "UPPER" => {
            let is_tr = args
                .first()
                .and_then(|a| match a {
                    FunctionArg::Expr(e) => infer_expr_collation(e, ctx),
                    FunctionArg::Star => None,
                })
                .is_some_and(|c| c.to_ascii_uppercase().starts_with("TURKISH"));
            BoundExpr {
                sql: format!(
                    "tsql_upper({}, {})",
                    arg_sqls.first().map(String::as_str).unwrap_or("NULL"),
                    if is_tr { 1 } else { 0 }
                ),
                sql_type: arg_types
                    .first()
                    .cloned()
                    .unwrap_or(SqlType::NVarChar(None)),
                nullable: true,
            }
        }
        "LOWER" => {
            let is_tr = args
                .first()
                .and_then(|a| match a {
                    FunctionArg::Expr(e) => infer_expr_collation(e, ctx),
                    FunctionArg::Star => None,
                })
                .is_some_and(|c| c.to_ascii_uppercase().starts_with("TURKISH"));
            BoundExpr {
                sql: format!(
                    "tsql_lower({}, {})",
                    arg_sqls.first().map(String::as_str).unwrap_or("NULL"),
                    if is_tr { 1 } else { 0 }
                ),
                sql_type: arg_types
                    .first()
                    .cloned()
                    .unwrap_or(SqlType::NVarChar(None)),
                nullable: true,
            }
        }
        "LTRIM" | "RTRIM" | "TRIM" => BoundExpr {
            sql: format!("{fn_upper}({})", arg_sqls.join(", ")),
            sql_type: arg_types
                .first()
                .cloned()
                .unwrap_or(SqlType::NVarChar(None)),
            nullable: true,
        },
        "YEAR" => BoundExpr {
            sql: format!("tsql_datepart('year', {})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "MONTH" => BoundExpr {
            sql: format!("tsql_datepart('month', {})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "DAY" => BoundExpr {
            sql: format!("tsql_datepart('day', {})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "COUNT" => BoundExpr {
            sql: format!("COUNT({distinct_prefix}{})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "COUNT_BIG" => BoundExpr {
            sql: format!("COUNT({distinct_prefix}{})", arg_sqls.join(", ")),
            sql_type: SqlType::BigInt,
            nullable: false,
        },
        "SUM" | "MIN" | "MAX" => {
            let ty = arg_types.first().cloned().unwrap_or(SqlType::Int);
            BoundExpr {
                sql: format!("{fn_upper}({distinct_prefix}{})", arg_sqls.join(", ")),
                sql_type: ty,
                nullable: true,
            }
        }
        "AVG" => {
            let arg_ty = arg_types.first().cloned().unwrap_or(SqlType::Float);
            let inner = arg_sqls.join(", ");
            if arg_ty.is_integer() {
                if over.is_some() {
                    BoundExpr {
                        sql: format!("AVG({distinct_prefix}{inner})"),
                        sql_type: arg_ty,
                        nullable: true,
                    }
                } else {
                    BoundExpr {
                        sql: format!("CAST(AVG({distinct_prefix}{inner}) AS INTEGER)"),
                        sql_type: arg_ty,
                        nullable: true,
                    }
                }
            } else if arg_ty.is_decimal() {
                if over.is_some() {
                    BoundExpr {
                        sql: format!("AVG({distinct_prefix}CAST({inner} AS REAL))"),
                        sql_type: SqlType::Decimal {
                            precision: 38,
                            scale: 6,
                        },
                        nullable: true,
                    }
                } else {
                    BoundExpr {
                        sql: format!(
                            "tsql_convert('DECIMAL(38,6)', AVG({distinct_prefix}CAST({inner} AS REAL)), 0, 0)"
                        ),
                        sql_type: SqlType::Decimal {
                            precision: 38,
                            scale: 6,
                        },
                        nullable: true,
                    }
                }
            } else {
                BoundExpr {
                    sql: format!("AVG({distinct_prefix}{inner})"),
                    sql_type: SqlType::Float,
                    nullable: true,
                }
            }
        }
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" => BoundExpr {
            sql: format!("{fn_upper}()"),
            sql_type: SqlType::BigInt,
            nullable: false,
        },
        "NTILE" => BoundExpr {
            sql: format!("NTILE({})", arg_sqls.join(", ")),
            sql_type: SqlType::BigInt,
            nullable: false,
        },
        "PERCENT_RANK" | "CUME_DIST" => BoundExpr {
            sql: format!("{fn_upper}()"),
            sql_type: SqlType::Float,
            nullable: false,
        },
        "GROUPING" => {
            let val = if let (Some(active), Some(FunctionArg::Expr(arg_e))) =
                (&ctx.active_grouping_set, args.first())
            {
                if active.iter().any(|g| crate::binder::exprs_match_group(g, arg_e)) {
                    0
                } else {
                    1
                }
            } else {
                0
            };
            BoundExpr {
                sql: val.to_string(),
                sql_type: SqlType::TinyInt,
                nullable: false,
            }
        }
        "CHECKSUM" => BoundExpr {
            sql: format!("tsql_checksum({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "BINARY_CHECKSUM" => BoundExpr {
            sql: format!("tsql_binary_checksum({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: false,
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
        "ENCRYPTBYPASSPHRASE" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_encryptbypassphrase({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarBinary(Some(8000)),
            nullable: true,
        },
        "DECRYPTBYPASSPHRASE" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_decryptbypassphrase({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarBinary(Some(8000)),
            nullable: true,
        },
        "COLLATIONPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_collationproperty({}, {})", arg_sqls[0], arg_sqls[1]),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "TYPEPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_typeproperty({}, {})", arg_sqls[0], arg_sqls[1]),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "ASSEMBLYPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_assemblyproperty({}, {})", arg_sqls[0], arg_sqls[1]),
            sql_type: SqlType::NVarChar(Some(256)),
            nullable: true,
        },
        "LOGINPROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!(
                "(CASE WHEN (({0}) IS NULL OR ({1}) IS NULL OR NOT (({0}) = tsql_suser_sname() COLLATE SQL_Latin1_General_CP1_CI_AS OR EXISTS(SELECT 1 FROM __view_sys_server_principals sp WHERE sp.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS) OR EXISTS(SELECT 1 FROM __sys_principals p WHERE p.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS))) THEN NULL \
                 WHEN UPPER(TRIM(({1}))) IN ('ISLOCKED', 'ISEXPIRED', 'ISMUSTCHANGE', 'BADPASSWORDCOUNT', 'HISTORYLENGTH', 'DAYSUNTILEXPIRATION') THEN 0 \
                 WHEN UPPER(TRIM(({1}))) = 'PASSWORDLASTSETTIME' THEN tsql_getdate() \
                 ELSE NULL END)",
                arg_sqls[0], arg_sqls[1]
            ),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "CHECKSUM_AGG" => BoundExpr {
            sql: format!("tsql_checksum_agg({distinct_prefix}{})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "JSON_MODIFY" => {
            let is_raw = arg_is_raw.get(2).copied().unwrap_or(false);
            let sql = if arg_sqls.len() == 3 {
                format!(
                    "tsql_json_modify({}, {}, {}, {})",
                    arg_sqls[0],
                    arg_sqls[1],
                    arg_sqls[2],
                    if is_raw { 1 } else { 0 }
                )
            } else {
                format!("tsql_json_modify({})", arg_sqls.join(", "))
            };
            BoundExpr {
                sql,
                sql_type: SqlType::NVarChar(None),
                nullable: true,
            }
        }
        "TYPE_NAME" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!("tsql_type_name({})", arg_sqls[0]),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "OBJECT_DEFINITION" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT definition FROM __sys_modules WHERE object_id = ({}) LIMIT 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "OBJECT_NAME" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "COALESCE((SELECT t.name FROM __sys_tables t WHERE t.object_id = ({0}) LIMIT 1), (SELECT m.name FROM __sys_modules m WHERE m.object_id = ({0}) LIMIT 1))",
                arg_sqls[0]
            ),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "DATABASE_PRINCIPAL_ID" => {
            let sql = if let Some(arg) = arg_sqls.first() {
                format!(
                    "(CASE LOWER(TRIM(({arg}))) WHEN 'dbo' THEN 1 WHEN 'guest' THEN 2 WHEN 'public' THEN 0 WHEN 'db_owner' THEN 16384 ELSE 1 END)"
                )
            } else {
                "1".to_string()
            };
            BoundExpr {
                sql,
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "COLUMNPROPERTY" if arg_sqls.len() >= 3 => BoundExpr {
            sql: format!(
                "(SELECT CASE UPPER(({2})) WHEN 'ALLOWSNULL' THEN c.is_nullable WHEN 'ISIDENTITY' THEN c.is_identity WHEN 'ISCOMPUTED' THEN c.is_computed WHEN 'CHARMAXLEN' THEN CASE WHEN c.max_length IN (-1, 0) THEN c.max_length WHEN c.system_type_id IN (231, 239) THEN c.max_length / 2 ELSE c.max_length END ELSE NULL END FROM __sys_columns c WHERE c.object_id = ({0}) AND c.name = ({1}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                arg_sqls[0], arg_sqls[1], arg_sqls[2]
            ),
            sql_type: SqlType::Int,
            nullable: true,
        },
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
        "CEILING" => {
            let ret_ty = match arg_types.first() {
                Some(SqlType::Decimal { precision, .. }) => SqlType::Decimal {
                    precision: *precision,
                    scale: 0,
                },
                Some(other) => other.clone(),
                None => SqlType::Float,
            };
            BoundExpr {
                sql: format!("CEIL({})", arg_sqls.join(", ")),
                sql_type: ret_ty,
                nullable: true,
            }
        }
        "FLOOR" => {
            let ret_ty = match arg_types.first() {
                Some(SqlType::Decimal { precision, .. }) => SqlType::Decimal {
                    precision: *precision,
                    scale: 0,
                },
                Some(other) => other.clone(),
                None => SqlType::Float,
            };
            BoundExpr {
                sql: format!("FLOOR({})", arg_sqls.join(", ")),
                sql_type: ret_ty,
                nullable: true,
            }
        }
        "ABS" => BoundExpr {
            sql: format!("{fn_upper}({})", arg_sqls.join(", ")),
            sql_type: arg_types.first().cloned().unwrap_or(SqlType::Float),
            nullable: true,
        },
        "SIGN" => BoundExpr {
            sql: format!("tsql_sign({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "ROUND" => BoundExpr {
            sql: format!("tsql_round({})", arg_sqls.join(", ")),
            sql_type: arg_types.first().cloned().unwrap_or(SqlType::Float),
            nullable: true,
        },
        "POWER" => BoundExpr {
            sql: format!("tsql_power({})", arg_sqls.join(", ")),
            sql_type: SqlType::Float,
            nullable: true,
        },
        "SQRT" => BoundExpr {
            sql: format!("tsql_sqrt({})", arg_sqls.join(", ")),
            sql_type: SqlType::Float,
            nullable: true,
        },
        "LOG" => BoundExpr {
            sql: format!("tsql_log({})", arg_sqls.join(", ")),
            sql_type: SqlType::Float,
            nullable: true,
        },
        "LOG10" => BoundExpr {
            sql: format!("tsql_log10({})", arg_sqls.join(", ")),
            sql_type: SqlType::Float,
            nullable: true,
        },
        "EXP" => BoundExpr {
            sql: format!("tsql_exp({})", arg_sqls.join(", ")),
            sql_type: SqlType::Float,
            nullable: true,
        },
        "DATEFROMPARTS" => BoundExpr {
            sql: format!("tsql_datefromparts({})", arg_sqls.join(", ")),
            sql_type: SqlType::Date,
            nullable: true,
        },
        "TIMEFROMPARTS" => BoundExpr {
            sql: format!("tsql_timefromparts({})", arg_sqls.join(", ")),
            sql_type: SqlType::Time(7),
            nullable: true,
        },
        "DATETIME2FROMPARTS" => BoundExpr {
            sql: format!("tsql_datetime2fromparts({})", arg_sqls.join(", ")),
            sql_type: SqlType::DateTime2(7),
            nullable: true,
        },
        "DATETIMEFROMPARTS" => BoundExpr {
            sql: format!("tsql_datetimefromparts({})", arg_sqls.join(", ")),
            sql_type: SqlType::DateTime,
            nullable: true,
        },
        "SMALLDATETIMEFROMPARTS" => BoundExpr {
            sql: format!("tsql_smalldatetimefromparts({})", arg_sqls.join(", ")),
            sql_type: SqlType::DateTime,
            nullable: true,
        },
        "DATETIMEOFFSETFROMPARTS" => BoundExpr {
            sql: format!("tsql_datetimeoffsetfromparts({})", arg_sqls.join(", ")),
            sql_type: SqlType::DateTimeOffset(7),
            nullable: true,
        },
        "ISDATE" => BoundExpr {
            sql: format!("tsql_isdate({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "ISNUMERIC" => BoundExpr {
            sql: format!("tsql_isnumeric({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "XACT_STATE" => {
            let (ty, val) = ctx.resolve_sys_var("XACT_STATE")?;
            let idx = ctx.push_param(val);
            BoundExpr {
                sql: format!("?{idx}"),
                sql_type: ty,
                nullable: false,
            }
        }
        "STRING_AGG" => {
            let order_clause = if let Some(ob) = within_group {
                let mut o_sqls = Vec::new();
                for o in ob {
                    let bo = lower_expr(&o.expr, ctx, scope)?;
                    let dir = if o.asc { "ASC" } else { "DESC" };
                    o_sqls.push(format!("{} {dir}", bo.sql));
                }
                format!(" ORDER BY {}", o_sqls.join(", "))
            } else {
                String::new()
            };
            BoundExpr {
                sql: format!("GROUP_CONCAT({}{order_clause})", arg_sqls.join(", ")),
                sql_type: SqlType::NVarChar(None),
                nullable: true,
            }
        }
        "JSON_VALUE" => BoundExpr {
            sql: format!("tsql_json_value({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(4000)),
            nullable: true,
        },
        "JSON_QUERY" => BoundExpr {
            sql: format!("tsql_json_query({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
        "JSON_PATH_EXISTS" => BoundExpr {
            sql: format!("tsql_json_path_exists({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "GREATEST" | "LEAST" => {
            if ctx.vars.compat_level() < 160 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    format!("'{fn_upper}' is not a recognized built-in function name."),
                ));
            }
            let sql_fn = if fn_upper == "GREATEST" {
                "tsql_greatest"
            } else {
                "tsql_least"
            };
            let ret_ty = promote_greatest_type(&arg_types);
            BoundExpr {
                sql: format!("{sql_fn}({})", arg_sqls.join(", ")),
                sql_type: ret_ty,
                nullable: true,
            }
        }
        "DATE_BUCKET" => {
            if ctx.vars.compat_level() < 160 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'DATE_BUCKET' is not a recognized built-in function name.",
                ));
            }
            if args.len() < 3 {
                return Err(SqlError::syntax("DATE_BUCKET requires at least 3 arguments.", 1));
            }
            let part_str = match &args[0] {
                FunctionArg::Expr(Expr::Ident(s)) => s.clone(),
                FunctionArg::Expr(Expr::String { value, .. }) => value.clone(),
                _ => return Err(SqlError::syntax("Invalid datepart argument.", 1)),
            };
            let p_idx = ctx.push_param(SqlValue::String(part_str));
            let b_num = lower_expr(match &args[1] {
                FunctionArg::Expr(e) => e,
                FunctionArg::Star => return Err(SqlError::syntax("Invalid DATE_BUCKET argument.", 1)),
            }, ctx, scope)?;
            let b_date = lower_expr(match &args[2] {
                FunctionArg::Expr(e) => e,
                FunctionArg::Star => return Err(SqlError::syntax("Invalid DATE_BUCKET argument.", 1)),
            }, ctx, scope)?;
            let mut db_args = vec![format!("?{p_idx}"), b_num.sql, b_date.sql];
            let mut ty = b_date.sql_type;
            if let Some(FunctionArg::Expr(orig_e)) = args.get(3) {
                let b_orig = lower_expr(orig_e, ctx, scope)?;
                if matches!(b_orig.sql_type, SqlType::DateTime2(_) | SqlType::DateTime) {
                    ty = b_orig.sql_type;
                }
                db_args.push(b_orig.sql);
            }
            if !matches!(ty, SqlType::Date | SqlType::DateTime | SqlType::DateTime2(_)) {
                ty = SqlType::DateTime2(3);
            }
            BoundExpr {
                sql: format!("tsql_date_bucket({})", db_args.join(", ")),
                sql_type: ty,
                nullable: true,
            }
        }
        "ISJSON" => BoundExpr {
            sql: format!("tsql_isjson({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "FORMAT" => BoundExpr {
            sql: format!("tsql_format({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(4000)),
            nullable: true,
        },
        "EOMONTH" => BoundExpr {
            sql: format!("tsql_eomonth({})", arg_sqls.join(", ")),
            sql_type: SqlType::Date,
            nullable: true,
        },
        "SERVERPROPERTY" => BoundExpr {
            sql: format!("tsql_serverproperty({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(256)),
            nullable: true,
        },
        "DATABASEPROPERTYEX" => BoundExpr {
            sql: format!("tsql_databasepropertyex({})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(Some(256)),
            nullable: true,
        },
        "OBJECTPROPERTY" => {
            let id_e = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            let prop_e = arg_sqls.get(1).map(|s| s.as_str()).unwrap_or("''");
            BoundExpr {
                sql: lower_objectproperty_sql(id_e, prop_e, false),
                sql_type: SqlType::Int,
                nullable: true,
            }
        }
        "OBJECTPROPERTYEX" => {
            let id_e = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
            let prop_e = arg_sqls.get(1).map(|s| s.as_str()).unwrap_or("''");
            BoundExpr {
                sql: lower_objectproperty_sql(id_e, prop_e, true),
                sql_type: SqlType::NVarChar(Some(128)),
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
                      WHEN 'ISCLUSTERED' THEN i.is_primary_key \
                      WHEN 'ISFULLTEXTKEY' THEN 0 \
                      WHEN 'ISDISABLED' THEN 0 \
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
        "NEWSEQUENTIALID" => BoundExpr {
            sql: "tsql_newid()".into(),
            sql_type: SqlType::UniqueIdentifier,
            nullable: false,
        },
        "HOST_NAME" | "APP_NAME" => BoundExpr {
            sql: "'pockettsql-client'".into(),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: false,
        },
        "HOST_ID" => BoundExpr {
            sql: "tsql_host_id()".into(),
            sql_type: SqlType::Char(10),
            nullable: false,
        },
        "MAX_CONNECTIONS" => BoundExpr {
            sql: "32767".into(),
            sql_type: SqlType::Int,
            nullable: false,
        },
        "USER_NAME" => {
            if arg_sqls.is_empty() {
                let u_idx = ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
                BoundExpr {
                    sql: format!("?{u_idx}"),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: false,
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
                    "(CASE WHEN (({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS = 'public') \
                     OR (lower(?{cur_idx}) IN ('dbo', 'sa') AND ({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS = 'db_owner') \
                     OR EXISTS(SELECT 1 FROM __sys_role_members rm \
                       JOIN __sys_principals r ON r.principal_id = rm.role_principal_id \
                       JOIN __sys_principals u ON u.principal_id = rm.member_principal_id \
                       WHERE u.name = ?{cur_idx} COLLATE SQL_Latin1_General_CP1_CI_AS \
                         AND r.name = ({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                     THEN 1 ELSE 0 END)"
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
                     WHEN NOT EXISTS(SELECT 1 FROM __sys_principals rp WHERE rp.type = 'R' AND rp.name = ({role_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS) THEN NULL \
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
            let cur = ctx.vars.current_user().to_string();
            if cur.eq_ignore_ascii_case("dbo") || cur.eq_ignore_ascii_case("sa") {
                BoundExpr {
                    sql: "1".into(),
                    sql_type: SqlType::Int,
                    nullable: true,
                }
            } else {
                let sec_expr = arg_sqls.first().map(|s| s.as_str()).unwrap_or("NULL");
                let perm_expr = arg_sqls.get(2).map(|s| s.as_str()).unwrap_or("''");
                let obj_lookup = format!(
                    "COALESCE(\
                       (SELECT t.object_id FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id \
                        WHERE (s.name || '.' || t.name) = ({sec_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS \
                           OR t.name = ({sec_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1),\
                       (SELECT m.object_id FROM __sys_modules m JOIN __sys_schemas s ON s.schema_id = m.schema_id \
                        WHERE (s.name || '.' || m.name) = ({sec_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS \
                           OR m.name = ({sec_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1),\
                       0)"
                );
                let cur_idx = ctx.push_param(SqlValue::String(cur));
                BoundExpr {
                    sql: format!(
                        "(CASE WHEN EXISTS( \
                           SELECT 1 FROM __sys_permissions p \
                           JOIN __sys_principals u ON (u.principal_id = p.grantee_principal_id OR u.principal_id IN (SELECT rm.member_principal_id FROM __sys_role_members rm WHERE rm.role_principal_id = p.grantee_principal_id)) \
                           WHERE u.name = ?{cur_idx} COLLATE SQL_Latin1_General_CP1_CI_AS \
                             AND p.permission_name = ({perm_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS \
                             AND (({sec_expr}) IS NULL OR p.major_id = 0 OR p.major_id = ({obj_lookup})) \
                             AND p.state = 'G' \
                         ) AND NOT EXISTS( \
                           SELECT 1 FROM __sys_permissions p \
                           JOIN __sys_principals u ON (u.principal_id = p.grantee_principal_id OR u.principal_id IN (SELECT rm.member_principal_id FROM __sys_role_members rm WHERE rm.role_principal_id = p.grantee_principal_id)) \
                           WHERE u.name = ?{cur_idx} COLLATE SQL_Latin1_General_CP1_CI_AS \
                             AND p.permission_name = ({perm_expr}) COLLATE SQL_Latin1_General_CP1_CI_AS \
                             AND (({sec_expr}) IS NULL OR p.major_id = 0 OR p.major_id = ({obj_lookup})) \
                             AND p.state = 'D' \
                         ) THEN 1 ELSE 0 END)"
                    ),
                    sql_type: SqlType::Int,
                    nullable: true,
                }
            }
        }
        "SCHEMA_ID" => {
            if arg_sqls.is_empty() {
                BoundExpr {
                    sql: "1".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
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
                BoundExpr {
                    sql: "'dbo'".into(),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: false,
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
        "COL_LENGTH" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!(
                "(SELECT c.max_length FROM __sys_columns c JOIN __sys_tables t ON t.object_id = c.object_id JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE ((s.name || '.' || t.name) = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS OR t.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS) AND c.name = ({1}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)",
                arg_sqls[0], arg_sqls[1]
            ),
            sql_type: SqlType::SmallInt,
            nullable: true,
        },
        "IDENT_CURRENT" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "COALESCE((SELECT sq.seq FROM sqlite_sequence sq JOIN __sys_tables t ON t.physical_name = sq.name JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE (s.name || '.' || t.name) = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS OR t.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1), 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::Decimal {
                precision: 38,
                scale: 0,
            },
            nullable: true,
        },
        "IDENT_SEED" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT c.identity_seed FROM __sys_columns c JOIN __sys_tables t ON t.object_id = c.object_id JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE ((s.name || '.' || t.name) = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS OR t.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS) AND c.is_identity = 1 LIMIT 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::Decimal {
                precision: 38,
                scale: 0,
            },
            nullable: true,
        },
        "IDENT_INCR" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "(SELECT c.identity_increment FROM __sys_columns c JOIN __sys_tables t ON t.object_id = c.object_id JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE ((s.name || '.' || t.name) = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS OR t.name = ({0}) COLLATE SQL_Latin1_General_CP1_CI_AS) AND c.is_identity = 1 LIMIT 1)",
                arg_sqls[0]
            ),
            sql_type: SqlType::Decimal {
                precision: 38,
                scale: 0,
            },
            nullable: true,
        },
        "SQL_VARIANT_PROPERTY" if arg_sqls.len() >= 2 => BoundExpr {
            sql: format!("tsql_variant_property({}, {})", arg_sqls[0], arg_sqls[1]),
            sql_type: SqlType::NVarChar(Some(256)),
            nullable: true,
        },
        "OBJECT_SCHEMA_NAME" if !arg_sqls.is_empty() => BoundExpr {
            sql: format!(
                "COALESCE((SELECT s.name FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE t.object_id = ({0}) LIMIT 1), (SELECT s.name FROM __sys_modules m JOIN __sys_schemas s ON s.schema_id = m.schema_id WHERE m.object_id = ({0}) LIMIT 1))",
                arg_sqls[0]
            ),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: true,
        },
        "STR" => BoundExpr {
            sql: format!("tsql_str({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarChar(None),
            nullable: true,
        },
        "DIFFERENCE" => BoundExpr {
            sql: format!("tsql_difference({})", arg_sqls.join(", ")),
            sql_type: SqlType::Int,
            nullable: true,
        },
        "HASHBYTES" if arg_sqls.len() >= 2 => {
            let is_uni = i32::from(matches!(
                arg_types.get(1),
                Some(SqlType::NVarChar(_) | SqlType::NChar(_))
            ));
            BoundExpr {
                sql: format!("tsql_hashbytes({}, {}, {is_uni})", arg_sqls[0], arg_sqls[1]),
                sql_type: SqlType::VarBinary(Some(8000)),
                nullable: true,
            }
        }
        "COMPRESS" if !arg_sqls.is_empty() => {
            let is_uni = i32::from(matches!(
                arg_types.first(),
                Some(SqlType::NVarChar(_) | SqlType::NChar(_))
            ));
            BoundExpr {
                sql: format!("tsql_compress({}, {is_uni})", arg_sqls[0]),
                sql_type: SqlType::VarBinary(None),
                nullable: true,
            }
        }
        "DECOMPRESS" => BoundExpr {
            sql: format!("tsql_decompress({})", arg_sqls.join(", ")),
            sql_type: SqlType::VarBinary(None),
            nullable: true,
        },
        "VARP" | "VAR" | "STDEVP" | "STDEV" => {
            let sql_fn = format!("tsql_{}", fn_upper.to_ascii_lowercase());
            BoundExpr {
                sql: format!("{sql_fn}({distinct_prefix}{})", arg_sqls.join(", ")),
                sql_type: SqlType::Float,
                nullable: true,
            }
        }
        "PI" => BoundExpr {
            sql: "tsql_pi()".into(),
            sql_type: SqlType::Float,
            nullable: false,
        },
        "SIN" | "COS" | "TAN" | "COT" | "ACOS" | "ASIN" | "ATAN" | "ATN2" | "DEGREES"
        | "RADIANS" => {
            let sql_fn = format!("tsql_{}", fn_upper.to_ascii_lowercase());
            let ty = if matches!(fn_upper.as_str(), "DEGREES" | "RADIANS")
                && matches!(arg_types.first(), Some(SqlType::Decimal { .. }))
            {
                SqlType::Decimal {
                    precision: 38,
                    scale: 10,
                }
            } else {
                SqlType::Float
            };
            BoundExpr {
                sql: format!("{sql_fn}({})", arg_sqls.join(", ")),
                sql_type: ty,
                nullable: true,
            }
        }
        "LEFT_SHIFT" | "RIGHT_SHIFT" => {
            if ctx.vars.compat_level() < 160 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    format!("'{fn_upper}' is not a recognized built-in function name."),
                ));
            }
            let sql_fn = format!("tsql_{}", fn_upper.to_ascii_lowercase());
            BoundExpr {
                sql: format!("{sql_fn}({})", arg_sqls.join(", ")),
                sql_type: arg_types.first().cloned().unwrap_or(SqlType::BigInt),
                nullable: true,
            }
        }
        "GET_BIT" => {
            if ctx.vars.compat_level() < 160 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'GET_BIT' is not a recognized built-in function name.",
                ));
            }
            BoundExpr {
                sql: format!("tsql_get_bit({})", arg_sqls.join(", ")),
                sql_type: SqlType::Bit,
                nullable: true,
            }
        }
        "SET_BIT" => {
            if ctx.vars.compat_level() < 160 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'SET_BIT' is not a recognized built-in function name.",
                ));
            }
            BoundExpr {
                sql: format!("tsql_set_bit({})", arg_sqls.join(", ")),
                sql_type: arg_types.first().cloned().unwrap_or(SqlType::BigInt),
                nullable: true,
            }
        }
        "APPROX_COUNT_DISTINCT" => BoundExpr {
            sql: format!("COUNT(DISTINCT {})", arg_sqls.join(", ")),
            sql_type: SqlType::BigInt,
            nullable: false,
        },
        "JSON_CONTAINS" => BoundExpr {
            sql: format!("tsql_json_contains({})", arg_sqls.join(", ")),
            sql_type: SqlType::Bit,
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
        "BIT_COUNT" => {
            if ctx.vars.compat_level() < 160 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'BIT_COUNT' is not a recognized built-in function name.",
                ));
            }
            BoundExpr {
                sql: format!("tsql_bit_count({})", arg_sqls.join(", ")),
                sql_type: SqlType::BigInt,
                nullable: true,
            }
        }
        other => BoundExpr {
            sql: format!("{other}({distinct_prefix}{})", arg_sqls.join(", ")),
            sql_type: SqlType::NVarChar(None),
            nullable: true,
        },
    };

    if let Some(w) = over {
        let resolved_w = if let Some(ref_name) = &w.window_ref {
            let base = ctx
                .window_defs
                .get(&ref_name.to_ascii_lowercase())
                .cloned()
                .ok_or_else(|| {
                    SqlError::new(
                        10751,
                        15,
                        1,
                        format!("The window name '{ref_name}' does not exist in the current scope."),
                    )
                })?;
            let mut merged_pb = base.partition_by;
            if !w.partition_by.is_empty() {
                merged_pb = w.partition_by.clone();
            }
            let mut merged_ob = base.order_by;
            if !w.order_by.is_empty() {
                merged_ob.extend(w.order_by.clone());
            }
            let merged_frame = w.frame.clone().or(base.frame);
            pockettsql_parser::WindowSpec {
                window_ref: None,
                partition_by: merged_pb,
                order_by: merged_ob,
                frame: merged_frame,
            }
        } else {
            w.clone()
        };
        let mut over_parts = Vec::new();
        if !resolved_w.partition_by.is_empty() {
            let mut p_sqls = Vec::new();
            for p in &resolved_w.partition_by {
                p_sqls.push(lower_expr(p, ctx, scope)?.sql);
            }
            over_parts.push(format!("PARTITION BY {}", p_sqls.join(", ")));
        }
        if !resolved_w.order_by.is_empty() {
            let mut o_sqls = Vec::new();
            for o in &resolved_w.order_by {
                let bo = lower_expr(&o.expr, ctx, scope)?;
                let dir = if o.asc { "ASC" } else { "DESC" };
                o_sqls.push(format!("{} {dir}", bo.sql));
            }
            over_parts.push(format!("ORDER BY {}", o_sqls.join(", ")));
        }
        if let Some(frame) = &resolved_w.frame {
            over_parts.push(frame.clone());
        }
        base.sql = format!("{} OVER ({})", base.sql, over_parts.join(" "));
        if fn_upper == "AVG" {
            let arg_ty = arg_types.first().cloned().unwrap_or(SqlType::Float);
            if arg_ty.is_integer() {
                base.sql = format!("CAST(({}) AS INTEGER)", base.sql);
            } else if arg_ty.is_decimal() {
                base.sql = format!("tsql_convert('DECIMAL(38,6)', ({}), 0, 0)", base.sql);
            }
        }
    }

    Ok(base)
}

fn promote_greatest_type(types: &[SqlType]) -> SqlType {
    if types.iter().any(|t| matches!(t, SqlType::Float | SqlType::Real)) {
        return SqlType::Float;
    }
    let mut max_p = 0u8;
    let mut max_s = 0u8;
    let mut any_dec = false;
    for t in types {
        match t {
            SqlType::Decimal { precision, scale } => {
                any_dec = true;
                max_p = max_p.max(*precision);
                max_s = max_s.max(*scale);
            }
            SqlType::Money | SqlType::SmallMoney => {
                any_dec = true;
                max_p = max_p.max(19);
                max_s = max_s.max(4);
            }
            _ => {}
        }
    }
    if any_dec {
        return SqlType::Decimal {
            precision: max_p.max(12),
            scale: max_s,
        };
    }
    types
        .iter()
        .find(|t| **t != SqlType::Null)
        .cloned()
        .unwrap_or(SqlType::Int)
}

fn is_known_type_method(up: &str) -> bool {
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

fn parse_type_str(s: &str) -> SqlType {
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

fn lower_method_call(
    target_be: BoundExpr,
    method: &str,
    args: &[Expr],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let m_up = method.to_ascii_uppercase();
    let mut arg_be = Vec::with_capacity(args.len());
    for a in args {
        arg_be.push(lower_expr(a, ctx, scope)?);
    }

    match m_up.as_str() {
        "VALUE" if arg_be.len() >= 2 => {
            let type_str = match &args[1] {
                Expr::String { value, .. } => value.clone(),
                _ => "NVARCHAR(4000)".into(),
            };
            let ret_ty = parse_type_str(&type_str);
            let spec_idx = ctx.push_param(SqlValue::String(ret_ty.serialize_spec()));
            Ok(BoundExpr {
                sql: format!(
                    "tsql_convert(?{spec_idx}, tsql_xml_value({}, {}, {}), 0, 0)",
                    target_be.sql, arg_be[0].sql, arg_be[1].sql
                ),
                sql_type: ret_ty,
                nullable: true,
            })
        }
        "QUERY" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_xml_query({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Xml,
            nullable: true,
        }),
        "EXIST" if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_xml_exist({}, {})", target_be.sql, arg_be[0].sql),
            sql_type: SqlType::Bit,
            nullable: true,
        }),
        "TOSTRING" => {
            let fn_name = if matches!(target_be.sql_type, SqlType::Geometry | SqlType::Geography) {
                "tsql_spatial_as_text"
            } else {
                "tsql_hid_to_string"
            };
            Ok(BoundExpr {
                sql: format!("{fn_name}({})", target_be.sql),
                sql_type: SqlType::NVarChar(None),
                nullable: target_be.nullable,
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
        _ => Err(SqlError::syntax(format!("Unknown method '.{method}'."), 1)),
    }
}

fn lower_static_method_call(
    type_name: &str,
    method: &str,
    args: &[Expr],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let t_up = type_name.to_ascii_uppercase();
    let m_up = method.to_ascii_uppercase();
    let mut arg_be = Vec::with_capacity(args.len());
    for a in args {
        arg_be.push(lower_expr(a, ctx, scope)?);
    }

    match (t_up.as_str(), m_up.as_str()) {
        ("HIERARCHYID", "GETROOT") => Ok(BoundExpr {
            sql: "tsql_hid_root()".into(),
            sql_type: SqlType::HierarchyId,
            nullable: false,
        }),
        ("HIERARCHYID", "PARSE") if !arg_be.is_empty() => Ok(BoundExpr {
            sql: format!("tsql_hid_parse({})", arg_be[0].sql),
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
        _ => Err(SqlError::syntax(
            format!("Unsupported static method '{type_name}::{method}'."),
            1,
        )),
    }
}

fn lower_fulltext_predicate(
    fn_upper: &str,
    args: &[FunctionArg],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    if args.len() < 2 {
        return Err(SqlError::syntax(
            format!("{fn_upper} requires (column_or_star, search_condition)."),
            1,
        ));
    }
    let search_be = match &args[1] {
        FunctionArg::Expr(e) => lower_expr(e, ctx, scope)?,
        _ => return Err(SqlError::syntax("Invalid search condition.", 1)),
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
            .find(|(a, _)| a.eq_ignore_ascii_case(q))
            .cloned()
    } else if let Some(Expr::Ident(col)) = match &args[0] {
        FunctionArg::Expr(e) => Some(e),
        _ => None,
    } {
        ctx.table_aliases
            .iter()
            .find(|(_, m)| m.columns.iter().any(|c| c.name.eq_ignore_ascii_case(col)))
            .cloned()
            .or_else(|| ctx.table_aliases.first().cloned())
    } else {
        ctx.table_aliases.first().cloned()
    };

    if let Some((alias_name, tmeta)) = matched_alias
        && let Some(ft_meta) = find_fulltext_index(ctx.conn, tmeta.object_id)?
    {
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
        let rowid_ref = if ctx.table_aliases.len() > 1 || qual_opt.is_some() {
            format!("{}.rowid", sqlite_ident(&alias_name))
        } else {
            "rowid".to_string()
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

fn extract_scalar_udf_return(stmts: &[Stmt], subst: &mut HashMap<String, Expr>) -> Option<Expr> {
    for s in stmts {
        match s {
            Stmt::BeginEnd(inner) => {
                if let Some(e) = extract_scalar_udf_return(inner, subst) {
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
                    subst.insert(d.name.to_ascii_lowercase(), e);
                }
            }
            Stmt::SetVar {
                name,
                op: AssignOp::Assign,
                value,
            } => {
                let e = subst_expr(value, subst);
                subst.insert(name.to_ascii_lowercase(), e);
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

fn expr_contains_procid(expr: &Expr) -> bool {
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

fn resolve_scope_col(
    qual: Option<&str>,
    name: &str,
    scope: &[ScopeColumn],
    outer_len: usize,
) -> Result<ScopeColumn, SqlError> {
    if let Some(q) = qual {
        if let Some(c) = scope.iter().find(|c| {
            c.qualifier
                .as_deref()
                .map(|cq| cq.eq_ignore_ascii_case(q))
                .unwrap_or(false)
                && c.display_name.eq_ignore_ascii_case(name)
        }) {
            return Ok(c.clone());
        }
        return Err(SqlError::invalid_column(&format!("{q}.{name}")));
    }

    let local_len = scope.len().saturating_sub(outer_len);
    let local_matches: Vec<&ScopeColumn> = scope[..local_len]
        .iter()
        .filter(|c| c.display_name.eq_ignore_ascii_case(name))
        .collect();
    if !local_matches.is_empty() {
        if local_matches.len() > 1 {
            let first_q = local_matches[0].qualifier.as_deref().unwrap_or("");
            if local_matches
                .iter()
                .any(|m| !m.qualifier.as_deref().unwrap_or("").eq_ignore_ascii_case(first_q))
            {
                return Err(SqlError::new(
                    209,
                    16,
                    1,
                    format!("Ambiguous column name '{name}'."),
                ));
            }
        }
        return Ok(local_matches[0].clone());
    }

    if let Some(c) = scope[local_len..]
        .iter()
        .find(|c| c.display_name.eq_ignore_ascii_case(name))
    {
        return Ok(c.clone());
    }
    Err(SqlError::invalid_column(name))
}

pub(crate) fn widen_branch_type(cur: SqlType, next: &SqlType) -> SqlType {
    if cur == SqlType::Null {
        return next.clone();
    }
    if *next == SqlType::Null || cur == *next {
        return cur;
    }
    if (cur.is_numeric() || cur.is_decimal()) && (next.is_numeric() || next.is_decimal()) {
        if matches!(cur, SqlType::Float) || matches!(next, SqlType::Float) {
            return SqlType::Float;
        }
        if matches!(cur, SqlType::Real) || matches!(next, SqlType::Real) {
            return SqlType::Real;
        }
        if matches!(cur, SqlType::Decimal { .. }) || matches!(next, SqlType::Decimal { .. }) {
            return SqlType::Decimal {
                precision: 38,
                scale: dec_scale(&cur).max(dec_scale(next)),
            };
        }
        if matches!(cur, SqlType::Money | SqlType::SmallMoney)
            || matches!(next, SqlType::Money | SqlType::SmallMoney)
        {
            return SqlType::Money;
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

fn widen_numeric(a: &SqlType, b: &SqlType) -> SqlType {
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

fn dec_scale(ty: &SqlType) -> u8 {
    match ty {
        SqlType::Decimal { scale, .. } => *scale,
        SqlType::Money | SqlType::SmallMoney => 4,
        _ => 0,
    }
}

pub fn lower_correlated_subquery(
    sq: &pockettsql_parser::SelectStmt,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<crate::binder::BoundQuery, SqlError> {
    let prev = std::mem::take(&mut ctx.outer_scope);
    let mut combined = scope.to_vec();
    combined.extend(prev.iter().cloned());
    ctx.outer_scope = combined;
    ctx.outer_raw_json_cols.push(ctx.cur_raw_json_cols.clone());
    let res = crate::binder::lower_select_with_ctx(sq, ctx);
    ctx.outer_raw_json_cols.pop();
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
        if let Expr::String { value, .. } = expr {
            let bytes = parse_guid_str(value)?;
            let idx = ctx.push_param(SqlValue::Guid(bytes));
            return Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::UniqueIdentifier,
                nullable: false,
            });
        }
        let be = lower_expr(expr, ctx, scope)?;
        if be.sql_type.is_string() {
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
        let d = if matches!(target_col, SqlType::Money | SqlType::SmallMoney) {
            SqlDecimal::parse_money(value, matches!(target_col, SqlType::SmallMoney))?
        } else {
            SqlDecimal::parse(value)?
        };
        let idx = ctx.push_param(SqlValue::Decimal(d));
        return Ok(BoundExpr {
            sql: format!("?{idx}"),
            sql_type: target_col.clone(),
            nullable: false,
        });
    }
    if matches!(target_col, SqlType::SqlVariant) {
        let be = lower_expr(expr, ctx, scope)?;
        if !matches!(be.sql_type, SqlType::SqlVariant | SqlType::Null) {
            let spec_idx = ctx.push_param(SqlValue::String(be.sql_type.serialize_spec()));
            return Ok(BoundExpr {
                sql: format!("tsql_variant_pack(?{spec_idx}, {})", be.sql),
                sql_type: SqlType::SqlVariant,
                nullable: be.nullable,
            });
        }
        return Ok(be);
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
        let spec_idx = ctx.push_param(SqlValue::String(target_col.serialize_spec()));
        return Ok(BoundExpr {
            sql: format!("tsql_convert(?{spec_idx}, {}, 0, 0)", be.sql),
            sql_type: target_col.clone(),
            nullable: be.nullable,
        });
    }
    let _ = sql_value_to_sqlite_param(&SqlValue::Null);
    lower_expr(expr, ctx, scope)
}

fn infer_expr_collation(expr: &Expr, ctx: &BindContext<'_>) -> Option<String> {
    match expr {
        Expr::Collate { collation, .. } => {
            pockettsql_types::canonical_collation_name(collation).map(|s| s.to_string())
        }
        Expr::Ident(id) => {
            for (_, meta) in &ctx.table_aliases {
                if let Some(c) = meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(id)) {
                    return c.collation_name.clone();
                }
            }
            None
        }
        Expr::CompoundIdent(parts) if !parts.is_empty() => {
            let cname = parts[parts.len() - 1].as_str();
            if parts.len() >= 2 {
                let q = parts[parts.len() - 2].as_str();
                for (a, meta) in &ctx.table_aliases {
                    if a.eq_ignore_ascii_case(q)
                        && let Some(c) = meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(cname))
                    {
                        return c.collation_name.clone();
                    }
                }
            }
            for (_, meta) in &ctx.table_aliases {
                if let Some(c) = meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(cname)) {
                    return c.collation_name.clone();
                }
            }
            None
        }
        _ => None,
    }
}

fn lower_objectproperty_sql(id_e: &str, prop_e: &str, include_basetype: bool) -> String {
    let base_type_branch = if include_basetype {
        format!(
            "WHEN 'BASETYPE' THEN COALESCE(\
                (SELECT 'U' FROM __sys_tables t WHERE t.object_id = ({id_e}) LIMIT 1), \
                (SELECT m.object_type FROM __sys_modules m WHERE m.object_id = ({id_e}) LIMIT 1)\
            ) "
        )
    } else {
        String::new()
    };
    format!(
        "(CASE WHEN NOT (EXISTS(SELECT 1 FROM __sys_tables t WHERE t.object_id = ({id_e})) OR EXISTS(SELECT 1 FROM __sys_modules m WHERE m.object_id = ({id_e}))) THEN NULL \
          ELSE (CASE UPPER(TRIM(({prop_e}))) \
            {base_type_branch}\
            WHEN 'ISUSERTABLE' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_tables t WHERE t.object_id = ({id_e}) AND t.is_user_table = 1) THEN 1 ELSE 0 END \
            WHEN 'ISTABLE' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_tables t WHERE t.object_id = ({id_e})) THEN 1 ELSE 0 END \
            WHEN 'ISVIEW' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_modules m WHERE m.object_id = ({id_e}) AND m.object_type = 'V') THEN 1 ELSE 0 END \
            WHEN 'ISPROCEDURE' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_modules m WHERE m.object_id = ({id_e}) AND m.object_type = 'P') THEN 1 ELSE 0 END \
            WHEN 'ISSCALARFUNCTION' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_modules m WHERE m.object_id = ({id_e}) AND m.object_type = 'FN') THEN 1 ELSE 0 END \
            WHEN 'ISINLINEFUNCTION' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_modules m WHERE m.object_id = ({id_e}) AND m.object_type = 'IF') THEN 1 ELSE 0 END \
            WHEN 'ISTABLEFUNCTION' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_modules m WHERE m.object_id = ({id_e}) AND m.object_type IN ('TF', 'IF')) THEN 1 ELSE 0 END \
            WHEN 'ISTRIGGER' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_modules m WHERE m.object_id = ({id_e}) AND m.object_type = 'TR') THEN 1 ELSE 0 END \
            WHEN 'TABLEHASPRIMARYKEY' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = ({id_e}) AND i.is_primary_key = 1) THEN 1 ELSE 0 END \
            WHEN 'TABLEHASIDENTITY' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_columns c WHERE c.object_id = ({id_e}) AND c.is_identity = 1) THEN 1 ELSE 0 END \
            WHEN 'TABLEHASFOREIGNKEY' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_fks f WHERE f.parent_object_id = ({id_e})) THEN 1 ELSE 0 END \
            WHEN 'TABLEHASINDEX' THEN CASE WHEN EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = ({id_e})) THEN 1 ELSE 0 END \
            WHEN 'ISMSSHIPPED' THEN 0 \
            WHEN 'EXECISQUOTEDIDENTON' THEN 1 \
            WHEN 'EXECISANSINULLSON' THEN 1 \
            ELSE NULL END) \
          END)"
    )
}

fn lower_ident_expr(
    name: &str,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    match resolve_scope_col(None, name, scope, ctx.outer_scope.len()) {
        Ok(col) => Ok(BoundExpr {
            sql: col.sql_ref(),
            sql_type: col.sql_type,
            nullable: col.nullable,
        }),
        Err(_)
            if name.eq_ignore_ascii_case("CURRENT_USER")
                || name.eq_ignore_ascii_case("SESSION_USER")
                || name.eq_ignore_ascii_case("USER") =>
        {
            let u_idx = ctx.push_param(SqlValue::String(ctx.vars.current_user().to_string()));
            Ok(BoundExpr {
                sql: format!("?{u_idx}"),
                sql_type: SqlType::NVarChar(Some(128)),
                nullable: false,
            })
        }
        Err(_) if name.eq_ignore_ascii_case("SYSTEM_USER") => Ok(BoundExpr {
            sql: "tsql_suser_sname()".into(),
            sql_type: SqlType::NVarChar(Some(128)),
            nullable: false,
        }),
        Err(_) if name.eq_ignore_ascii_case("CURRENT_DATE") => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::invalid_column("CURRENT_DATE"));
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
