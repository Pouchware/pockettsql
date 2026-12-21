use std::collections::HashMap;

use pockettsql_catalog::find_fulltext_index;
use pockettsql_parser::{
    AssignOp, BinaryOp, Expr, FunctionArg, FunctionKind, ObjectName, Quantifier, Stmt, UnaryOp,
};
use pockettsql_types::{SqlDecimal, SqlError, SqlType, SqlValue, parse_guid_str};

use crate::binder::{BindContext, ScopeColumn};
use crate::lower::{sql_value_to_sqlite_param, sqlite_ident};
use crate::subst::subst_expr;

mod functions;
mod helpers;

use functions::*;
pub use helpers::{
    lower_comparison_operand, lower_correlated_subquery, normalize_literal_for_column,
};
pub(crate) use helpers::widen_branch_type;
use helpers::*;

#[derive(Debug, Clone)]
pub struct BoundExpr {
    pub sql: String,
    pub sql_type: SqlType,
    pub nullable: bool,
}

impl BoundExpr {
    /// Ordering keys are not projected values. Keep the two paths separate
    /// because a GUID key has a different byte layout from the stored UUID.
    pub(crate) fn into_order_sql(self) -> String {
        if self.sql_type == SqlType::UniqueIdentifier {
            format!("tsql_guid_key({})", self.sql)
        } else {
            self.with_key_collation().sql
        }
    }

    /// Computed keys cannot inherit comparison semantics from a declaration.
    /// Collation preserves the original value, including its time zone offset.
    pub(crate) fn with_key_collation(mut self) -> Self {
        if self.sql_type.is_decimal() {
            self.sql = format!("({}) COLLATE TSQL_DECIMAL", self.sql);
        } else if matches!(self.sql_type, SqlType::DateTimeOffset(_)) {
            self.sql = format!("({}) COLLATE DateTimeOffset_UTC", self.sql);
        }
        self
    }
}

fn checked_integer(sql: String, ty: &SqlType) -> String {
    match ty {
        SqlType::TinyInt | SqlType::SmallInt => format!("tsql_convert('{}', {sql}, 0, 0)", ty.serialize_spec()),
        SqlType::Int => format!("tsql_checked_int({sql})"),
        SqlType::BigInt => format!("tsql_checked_bigint({sql})"),
        _ => sql,
    }
}

// Simple CASE, IN and BETWEEN compare several values with one common type.
// Put the collation on the left: SQLite ignores collations on IN-list items.
fn normalize_typed_operands(values: &mut [BoundExpr]) {
    // Approximate numerics outrank exact numerics. SQLite compares INTEGER
    // and REAL without rounding the integer and stores DECIMAL as text.
    // Apply the common type before any predicate chooses its comparison key.
    if values.iter().any(|v| matches!(v.sql_type, SqlType::Float | SqlType::Real))
        && values.iter().all(|v| v.sql_type.is_numeric() || v.sql_type.is_string() || v.sql_type == SqlType::Null)
    {
        let ty = values.iter().map(|v| &v.sql_type).fold(SqlType::Null, widen_branch_type);
        for v in values.iter_mut().filter(|v| v.sql_type != ty && v.sql_type != SqlType::Null) {
            v.sql = branch_sql(std::mem::take(&mut v.sql), &v.sql_type, &ty);
            v.sql_type = ty.clone();
        }
        return;
    }
    if values.iter().any(|v| v.sql_type.is_datetime()) {
        let ty = values.iter().map(|v| &v.sql_type).fold(SqlType::Null, widen_branch_type);
        if ty.is_datetime() {
            for v in values.iter_mut() {
                if ty.common_temporal(&v.sql_type).is_some() && v.sql_type != ty {
                    v.sql = branch_sql(std::mem::take(&mut v.sql), &v.sql_type, &ty);
                    v.sql_type = ty.clone();
                }
            }
        }
    }

    if values.iter().any(|v| v.sql_type == SqlType::UniqueIdentifier) {
        for v in values.iter_mut().filter(|v| v.sql_type.is_string()) {
            v.sql = format!("tsql_convert('UNIQUEIDENTIFIER', {}, 0, 0)", v.sql);
            v.sql_type = SqlType::UniqueIdentifier;
        }
    }
}

fn comparison_keys(values: &mut [BoundExpr], collation: Option<String>) {
    normalize_typed_operands(values);
    if let Some(first) = values.first_mut() && matches!(first.sql_type, SqlType::DateTimeOffset(_)) {
        first.sql = format!("({}) COLLATE DateTimeOffset_UTC", first.sql);
        return;
    }
    if let Some(ty) = values.iter().map(|v| &v.sql_type)
        .filter(|t| t.is_numeric())
        .max_by_key(|t| (matches!(t, SqlType::Float | SqlType::Real), t.is_decimal(), t.max_length_bytes(), **t != SqlType::Bit))
        .cloned()
    {
        if ty.is_decimal() {
            for v in values {
                if v.sql_type.is_string() {
                    v.sql = format!("tsql_convert('{}', {}, 0, 0, 'text')", ty.serialize_spec(), v.sql);
                    v.sql_type = ty.clone();
                }
                v.sql = format!("CAST(({}) AS TEXT) COLLATE TSQL_DECIMAL", v.sql);
            }
            return;
        }
        for v in values.iter_mut().filter(|v| v.sql_type.is_string()) {
            v.sql = format!("tsql_convert('{}', {}, 0, 0, 'text')", ty.serialize_spec(), v.sql);
            v.sql_type = ty.clone();
        }
    } else if let Some(lhs) = values.first_mut() && lhs.sql_type.is_string() {
        let coll = collation.as_deref().unwrap_or("SQL_Latin1_General_CP1_CI_AS");
        lhs.sql = format!("({}) COLLATE {coll}", lhs.sql);
    }
}

// SQLite stores exact decimals as text. Preserve the distinction at integer casts.
pub(crate) fn conversion_source(source: &SqlType, target: &SqlType) -> &'static str {
    if *source == SqlType::Date && matches!(target, SqlType::DateTime2(_)) {
        return ", 'date'";
    }
    if matches!(target, SqlType::Binary(_) | SqlType::VarBinary(_)) {
        return match source {
            SqlType::NChar(_) | SqlType::NVarChar(_) => ", 'unicode'",
            SqlType::TinyInt | SqlType::Bit => ", 'byte'",
            SqlType::SmallInt => ", 'smallint'",
            SqlType::Int => ", 'int'",
            _ => "",
        };
    }
    if !target.is_integer() {
        return "";
    }
    match source {
        SqlType::Decimal { .. } => ", 'decimal'",
        ty if ty.is_string() => ", 'text'",
        _ => "",
    }
}

/// Normalize before set membership, aggregation or ordering. Changing only
/// output metadata is too late for SQLite to compare mixed storage classes.
pub(crate) fn branch_sql(sql: String, source: &SqlType, target: &SqlType) -> String {
    if source == target || *source == SqlType::Null {
        return sql;
    }
    if target.is_datetime() && (source.is_datetime() || source.is_string()) {
        let hint = conversion_source(source, target);
        return format!("tsql_convert('{}', {sql}, 0, 0{hint})", target.serialize_spec());
    }
    if target.is_numeric() && (source.is_numeric() || source.is_string()) {
        if target.is_integer() && source.is_integer() {
            return sql;
        }
        let spec = target.serialize_spec();
        let hint = conversion_source(source, target);
        return format!("tsql_convert('{spec}', {sql}, 0, 0{hint})");
    }
    sql
}

// Convert only the selected value. Wrapping the complete expression preserves
// CASE/COALESCE short-circuiting, including conversion failures in unused arms.
fn conditional_result(
    ctx: &mut BindContext<'_>,
    sql: String,
    types: &[SqlType],
    nullable: bool,
) -> BoundExpr {
    let ty = types.iter().fold(SqlType::Null, widen_branch_type);
    let sql = if (ty.is_datetime() || matches!(ty, SqlType::Real | SqlType::Float))
        && types.iter().any(|t| t != &ty && *t != SqlType::Null) {
        format!("tsql_convert('{}', {sql}, 0, 0)", ty.serialize_spec())
    } else if ty.is_integer() && types.iter().any(SqlType::is_string) {
        let idx = ctx.push_param(SqlValue::String(ty.serialize_spec()));
        format!("tsql_convert(?{idx}, {sql}, 0, 0, 'text')")
    } else {
        sql
    };
    BoundExpr { sql, sql_type: ty, nullable }
}

pub fn lower_expr(
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    lower_with_origin(expr, ctx, scope, &mut false)
}

// Only the outermost expression can be a direct projection. Nested
// identifiers (including unary +id) do not export column properties.
pub(crate) fn lower_projection(
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<(BoundExpr, bool), SqlError> {
    let mut identity = false;
    let value = lower_with_origin(expr, ctx, scope, &mut identity)?;
    Ok((value, identity))
}

fn lower_with_origin(
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
    identity: &mut bool,
) -> Result<BoundExpr, SqlError> {
    if ctx.grouping.as_ref().and_then(|group| group.omitted(expr)) == Some(true) {
        // Bind once against input scope to keep type, errors and placeholders.
        // SQLite's lazy CASE suppresses evaluation of the absent key.
        let group = ctx.grouping.take();
        let source = lower_expr(expr, ctx, scope);
        ctx.grouping = group;
        let source = source?;
        return Ok(BoundExpr {
            sql: format!("CASE WHEN 0 THEN {} END", source.sql),
            sql_type: source.sql_type,
            nullable: true,
        });
    }
    if ctx.output_object.is_some() && matches!(expr, Expr::Subquery(_) | Expr::Exists { .. }
        | Expr::InSubquery { .. } | Expr::QuantifiedCompare { .. }) {
        return Err(SqlError::new(1046, 15, 1, "Subqueries are not allowed in this context. Only scalar expressions are allowed."));
    }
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
                // Decimal constants use the smallest precision that preserves trailing zeros.
                let digits = d.unscaled.unsigned_abs().checked_ilog10().unwrap_or(0) + 1;
                let precision = scale.max(digits as u8).min(38);
                let idx = ctx.push_param(SqlValue::Decimal(d));
                Ok(BoundExpr {
                    sql: format!("?{idx}"),
                    sql_type: SqlType::Decimal {
                        precision,
                        scale,
                    },
                    nullable: false,
                })
            }
        }
        Expr::String { value, is_unicode } => {
            let ty = SqlType::inferred_text(value, *is_unicode);
            let idx = ctx.push_param(SqlValue::String(value.clone()));
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: ty,
                nullable: false,
            })
        }
        Expr::Binary(b) => {
            let ty = SqlType::inferred_binary(b.len());
            let idx = ctx.push_param(SqlValue::Binary(b.clone()));
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: ty,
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
                lower_ident_expr(name, ctx, scope, identity)
            }
        }
        Expr::Ident(name) => lower_ident_expr(name, ctx, scope, identity),
        Expr::CompoundIdent(parts) => {
            let col_name = parts.last().map(|s| s.as_str()).unwrap_or("");
            if parts.len() == 2 && col_name == "__pockettsql_tgt_rowid" {
                let key = pockettsql_catalog::schema::storage_rowid(scope.iter()
                    .filter(|c| c.qualifier.as_deref().is_some_and(|q| q.eq_ignore_ascii_case(&parts[0])))
                    .map(|c| c.physical_name.as_str()))?;
                return Ok(BoundExpr {
                    sql: format!("{}.{key}", sqlite_ident(&parts[0])),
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
                Ok(col) => {
                    ctx.check_output_column(col.qualifier.as_deref())?;
                    *identity = col.is_identity;
                    Ok(BoundExpr { sql: col.sql_ref(), sql_type: col.sql_type, nullable: col.nullable })
                },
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
                        let ty = match inner.sql_type {
                            SqlType::TinyInt => SqlType::SmallInt,
                            ty => ty,
                        };
                        Ok(BoundExpr {
                            sql: checked_integer(format!("(-({}))", inner.sql), &ty),
                            sql_type: ty,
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
                    sql: match inner.sql_type {
                        SqlType::TinyInt => format!("((~({})) & 255)", inner.sql),
                        SqlType::Bit => format!("((~({})) & 1)", inner.sql),
                        _ => format!("(~({}))", inner.sql),
                    },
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

            // Integer precedence wins over character strings, even for +.
            if matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod) {
                let mut convert = |text: &mut BoundExpr, ty: &SqlType| {
                    if text.sql_type.is_string() && ty.is_integer() && *ty != SqlType::Bit {
                        let idx = ctx.push_param(SqlValue::String(ty.serialize_spec()));
                        text.sql = format!("tsql_convert(?{idx}, {}, 0, 0, 'text')", text.sql);
                        text.sql_type = ty.clone();
                    }
                };
                convert(&mut l, &r.sql_type);
                convert(&mut r, &l.sql_type);
            }
            let arithmetic = |sql: String| {
                let sql_type = widen_numeric(&l.sql_type, &r.sql_type);
                let sql = if l.sql_type.is_integer() && r.sql_type.is_integer() {
                    checked_integer(sql, &sql_type)
                } else {
                    sql
                };
                Ok(BoundExpr { sql, sql_type, nullable })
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
                        arithmetic(format!("(({}) + ({}))", l.sql, r.sql))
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
                        arithmetic(format!("(({}) - ({}))", l.sql, r.sql))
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
                        arithmetic(format!("(({}) * ({}))", l.sql, r.sql))
                    }
                }
                BinaryOp::Div => {
                    if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                        let (p1, s1) = l.sql_type.precision_and_scale();
                        let (p2, s2) = r.sql_type.precision_and_scale();
                        let integral = p1 - s1 + s2;
                        let scale = (s1 + p2 + 1).max(6).min((38 - integral).max(6)) as u8;
                        let precision = (integral + i32::from(scale)).min(38) as u8;
                        Ok(BoundExpr {
                            sql: format!("tsql_dec_div({}, {}, {precision}, {scale})", l.sql, r.sql),
                            sql_type: SqlType::Decimal { precision, scale },
                            nullable,
                        })
                    } else if l.sql_type.is_integer() && r.sql_type.is_integer() {
                        arithmetic(format!("tsql_idiv({}, {})", l.sql, r.sql))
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
                    let mut operands = [l, r];
                    normalize_typed_operands(&mut operands);
                    let [l, r] = operands;
                    let sql = if matches!(op, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge)
                        && l.sql_type == SqlType::UniqueIdentifier && r.sql_type == SqlType::UniqueIdentifier
                    {
                        format!("({} {sym} {})", l.clone().into_order_sql(), r.clone().into_order_sql())
                    } else if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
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
                        let conv_l = format!("tsql_convert(?{spec_idx}, {}, 0, 0, 'text')", l.sql);
                        format!("(({conv_l}) {eff_sym} ({}))", r.sql)
                    } else if r.sql_type.is_string() && l.sql_type.is_numeric() {
                        let spec_idx = ctx.push_param(SqlValue::String(l.sql_type.serialize_spec()));
                        let conv_r = format!("tsql_convert(?{spec_idx}, {}, 0, 0, 'text')", r.sql);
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
            let mut operands = [lower_expr(left, ctx, scope)?, lower_expr(right, ctx, scope)?];
            normalize_typed_operands(&mut operands);
            let [l, r] = operands;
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
            let mut keys = vec![lhs];
            for item in list {
                keys.push(lower_comparison_operand(item, &keys[0].sql_type, ctx, scope)?);
            }
            comparison_keys(&mut keys, infer_expr_collation(expr, ctx));
            let items = keys[1..].iter().map(|v| v.sql.as_str()).collect::<Vec<_>>();
            Ok(BoundExpr {
                sql: format!("(({}) {kw} ({}))", keys[0].sql, items.join(", ")),
                sql_type: SqlType::Bit,
                nullable: keys.iter().any(|v| v.nullable),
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
            let [column] = sub.columns.as_slice() else {
                return Err(SqlError::new(116, 16, 1, "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS."));
            };
            let rhs = BoundExpr {
                sql: "__item".into(),
                sql_type: column.sql_type.clone(),
                nullable: column.nullable,
            };
            let mut keys = [lhs, rhs];
            comparison_keys(&mut keys, infer_expr_collation(expr, ctx));
            let [lhs, rhs] = keys;
            let query = if rhs.sql == "__item" {
                sub.sql
            } else {
                let name = crate::binder::private_cte_name("__in_values", &sub.sql);
                format!("WITH {name}(__item) AS ({}) SELECT {} FROM {name}", sub.sql, rhs.sql)
            };
            Ok(BoundExpr {
                sql: format!("(({}) {kw} ({query}))", lhs.sql),
                sql_type: SqlType::Bit,
                nullable: lhs.nullable || rhs.nullable,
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
            let mut keys = [v, lo, hi];
            comparison_keys(&mut keys, infer_expr_collation(expr, ctx));
            let [v, lo, hi] = keys;
            let kw = if *negated { "NOT BETWEEN" } else { "BETWEEN" };
            let nullable = v.nullable || lo.nullable || hi.nullable;
            let sql = format!("(({}) {kw} ({}) AND ({}))", v.into_order_sql(), lo.into_order_sql(), hi.into_order_sql());
            Ok(BoundExpr {
                sql,
                sql_type: SqlType::Bit,
                nullable,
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
            let [column] = sub.columns.as_slice() else {
                return Err(SqlError::new(116, 16, 1, "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS."));
            };
            // The left expression still references outer columns inside the
            // reduction. Neither its qualifier nor a bare name can be captured.
            let name = crate::binder::private_cte_name("__quantified", &format!("{} {}", lhs.sql, sub.sql));
            let item = crate::binder::private_cte_name("__item", &lhs.sql);
            let rhs = BoundExpr {
                sql: format!("{name}.{item}"),
                sql_type: column.sql_type.clone(),
                nullable: column.nullable,
            };
            let mut keys = [lhs, rhs];
            comparison_keys(&mut keys, infer_expr_collation(left, ctx));
            let [a, b] = keys;
            let (lhs, rhs) = (a.into_order_sql(), b.into_order_sql());
            // FALSE < UNKNOWN < TRUE. Reduce once, retaining empty-set identities
            // without repeating correlated subqueries or volatile expressions.
            let (aggregate, empty) = match quantifier {
                Quantifier::All => ("MIN", 2),
                Quantifier::Any => ("MAX", 0),
            };
            let sql = format!(
                "(WITH {name}({item}) AS ({}) SELECT CASE COALESCE({aggregate}(COALESCE(2 * (({lhs}) {sym} ({rhs})), 1)), {empty}) WHEN 0 THEN 0 WHEN 2 THEN 1 ELSE NULL END FROM {name})",
                sub.sql
            );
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
            let [column] = sub.columns.as_slice() else {
                return Err(SqlError::new(
                    116, 16, 1,
                    "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS.",
                ));
            };
            ctx.last_subquery_is_raw_json = sub.col_is_raw_json.first().copied().unwrap_or(false);
            // SQLite scalar subqueries silently discard every row after the first.
            // Inspect at most two rows of the completed relation in one pass.
            // COUNT(*) includes NULLs. The bare value is read only for a singleton.
            let sql = if matches!(&sq.body, pockettsql_parser::SetExpr::Query(q)
                if q.from.is_empty() && q.group_by_sets.is_none()) {
                format!("({})", sub.sql)
            } else {
                let source = crate::binder::private_cte_name("__scalar_input", &sub.sql);
                format!(
                    "(WITH {source}(v) AS ({}) SELECT CASE COUNT(*) WHEN 0 THEN NULL WHEN 1 THEN v ELSE tsql_err_512() END FROM (SELECT v FROM {source} LIMIT 2))",
                    sub.sql
                )
            };
            Ok(BoundExpr {
                sql,
                sql_type: column.sql_type.clone(),
                nullable: true,
            })
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            let mut parts = vec!["CASE".to_string()];
            let mut branch_types = Vec::with_capacity(when_clauses.len() + 1);
            let mut keys = Vec::with_capacity(when_clauses.len() + 1);
            if let Some(op) = operand {
                keys.push(lower_expr(op, ctx, scope)?);
                for (w, _) in when_clauses {
                    keys.push(lower_comparison_operand(w, &keys[0].sql_type, ctx, scope)?);
                }
                comparison_keys(&mut keys, infer_expr_collation(op, ctx));
                parts.push(keys[0].sql.clone());
            }
            for (idx, (w, t)) in when_clauses.iter().enumerate() {
                let when = if operand.is_some() {
                    keys[idx + 1].sql.clone()
                } else {
                    lower_expr(w, ctx, scope)?.sql
                };
                let bt = lower_expr(t, ctx, scope)?;
                branch_types.push(bt.sql_type);
                parts.push(format!("WHEN {when} THEN {}", bt.sql));
            }
            if let Some(el) = else_clause {
                let bel = lower_expr(el, ctx, scope)?;
                branch_types.push(bel.sql_type);
                parts.push(format!("ELSE {}", bel.sql));
            }
            parts.push("END".into());
            Ok(conditional_result(ctx, parts.join(" "), &branch_types, true))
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
            let is_widening_int = matches!(
                (&inner.sql_type, sql_type),
                (
                    SqlType::Bit
                        | SqlType::TinyInt
                        | SqlType::SmallInt
                        | SqlType::Int
                        | SqlType::BigInt,
                    SqlType::BigInt,
                ) | (
                    SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int,
                    SqlType::Int,
                ) | (
                    SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt,
                    SqlType::SmallInt,
                ) | (SqlType::Bit | SqlType::TinyInt, SqlType::TinyInt)
            );
            if is_widening_int {
                return Ok(BoundExpr {
                    sql: inner.sql,
                    sql_type: sql_type.clone(),
                    nullable: inner.nullable,
                });
            }
            let inner_sql = if inner.sql_type == SqlType::SqlVariant {
                format!("tsql_variant_unwrap({})", inner.sql)
            } else {
                inner.sql
            };
            let spec_idx = ctx.push_param(SqlValue::String(sql_type.serialize_spec()));
            let try_flag = if *is_try { 1 } else { 0 };
            let source = conversion_source(&inner.sql_type, sql_type);
            Ok(BoundExpr {
                sql: format!("tsql_convert(?{spec_idx}, {inner_sql}, 0, {try_flag}{source})"),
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
            let source = conversion_source(&inner.sql_type, sql_type);
            Ok(BoundExpr {
                sql: format!(
                    "tsql_convert(?{spec_idx}, {inner_sql}, {style_sql}, {try_flag}{source})"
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
            sql: format!("?{}", ctx.merge_action_slot.ok_or_else(|| SqlError::invalid_column("$action"))?),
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

