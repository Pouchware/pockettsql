use super::*;

pub(super) fn sql_as_i128(v: &SqlValue) -> Option<i128> {
    match v {
        SqlValue::Bit(b) => Some(if *b { 1 } else { 0 }),
        SqlValue::TinyInt(x) => Some(*x as i128),
        SqlValue::SmallInt(x) => Some(*x as i128),
        SqlValue::Int(x) => Some(*x as i128),
        SqlValue::BigInt(x) => Some(*x as i128),
        SqlValue::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0)
            } else {
                t.parse::<i128>().ok()
            }
        }
        SqlValue::Variant { value, .. } => sql_as_i128(value),
        _ => None,
    }
}

pub(super) fn sql_as_f64(v: &SqlValue) -> Option<f64> {
    match v {
        SqlValue::Bit(b) => Some(if *b { 1.0 } else { 0.0 }),
        SqlValue::TinyInt(x) => Some(*x as f64),
        SqlValue::SmallInt(x) => Some(*x as f64),
        SqlValue::Int(x) => Some(*x as f64),
        SqlValue::BigInt(x) => Some(*x as f64),
        SqlValue::Real(x) => Some(*x as f64),
        SqlValue::Float(x) => Some(*x),
        SqlValue::Decimal(d) => Some((d.unscaled as f64) / 10f64.powi(d.scale as i32)),
        SqlValue::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok()
            }
        }
        SqlValue::Variant { value, .. } => sql_as_f64(value),
        _ => None,
    }
}

pub(super) fn sql_as_string(v: &SqlValue) -> String {
    match v {
        SqlValue::Null => String::new(),
        SqlValue::String(s) => s.clone(),
        SqlValue::Bit(b) => if *b { "1".into() } else { "0".into() },
        SqlValue::TinyInt(x) => x.to_string(),
        SqlValue::SmallInt(x) => x.to_string(),
        SqlValue::Int(x) => x.to_string(),
        SqlValue::BigInt(x) => x.to_string(),
        SqlValue::Real(x) => x.to_string(),
        SqlValue::Float(x) => x.to_string(),
        SqlValue::Decimal(d) => d.to_string(),
        SqlValue::Date(d) => d.format("%Y-%m-%d").to_string(),
        SqlValue::DateTime2(dt) => pockettsql_types::temporal::format_timestamp(*dt),
        SqlValue::DateTimeOffset { dt, offset_minutes } => format!(
            "{} {}{:02}:{:02}",
            pockettsql_types::temporal::format_timestamp(*dt),
            if *offset_minutes < 0 { '-' } else { '+' },
            offset_minutes.unsigned_abs() / 60,
            offset_minutes.unsigned_abs() % 60
        ),
        SqlValue::Guid(g) => pockettsql_types::format_guid_upper(g),
        SqlValue::Binary(b) => format!("0x{}B", b.len()),
        SqlValue::Variant { value, .. } => sql_as_string(value),
    }
}

pub(super) fn eval_pure_const(expr: &Expr, vars: &dyn SessionVarsView) -> Option<SqlValue> {
    let empty_schema = RowSchema::from_vec(Vec::new());
    eval_expr(expr, &[], &empty_schema, vars).ok()
}

pub fn eval_predicate(
    expr: &Expr,
    row: &[SqlValue],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<bool, SqlError> {
    match eval_expr(expr, row, schema, vars)? {
        SqlValue::Bit(b) => Ok(b),
        SqlValue::Int(i) => Ok(i != 0),
        SqlValue::BigInt(i) => Ok(i != 0),
        SqlValue::Null => Ok(false),
        other => Ok(sql_as_i128(&other).is_some_and(|v| v != 0)),
    }
}

pub fn eval_expr(
    expr: &Expr,
    row: &[SqlValue],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<SqlValue, SqlError> {
    if matches!(expr, Expr::Ident(_) | Expr::CompoundIdent(_))
        && let Some(slot) = schema.resolve_slot(expr)
    {
        return Ok(row[slot].clone());
    }
    if let Expr::QuotedIdent(s) = expr {
        if !vars.quoted_identifier() {
            return Ok(SqlValue::String(s.clone()));
        }
        if let Some(slot) = schema.resolve_slot(expr) {
            return Ok(row[slot].clone());
        }
    }

    match expr {
        Expr::Null => Ok(SqlValue::Null),
        Expr::Bool(b) => Ok(SqlValue::Bit(*b)),
        Expr::Int(s) => {
            if let Ok(i) = s.parse::<i32>() {
                Ok(SqlValue::Int(i))
            } else if let Ok(b) = s.parse::<i64>() {
                Ok(SqlValue::BigInt(b))
            } else if let Ok(f) = s.parse::<f64>() {
                Ok(SqlValue::Float(f))
            } else {
                Err(SqlError::internal(format!("invalid int literal: {s}")))
            }
        }
        Expr::Float(s) => {
            if let Ok(d) = s.parse::<f64>() {
                Ok(SqlValue::Float(d))
            } else {
                Err(SqlError::internal(format!("invalid float literal: {s}")))
            }
        }
        Expr::String { value, .. } => Ok(SqlValue::String(value.clone())),
        Expr::Binary(b) => Ok(SqlValue::Binary(b.clone())),
        Expr::Var(name) => Ok(vars.get_var(name).map(|(_, v)| v).unwrap_or(SqlValue::Null)),
        Expr::SysVar(name) => Ok(vars.get_sys_var(name).map(|(_, v)| v).unwrap_or(SqlValue::Null)),
        Expr::Unary { op, expr } => {
            let v = eval_expr(expr, row, schema, vars)?;
            if v.is_null() {
                return Ok(SqlValue::Null);
            }
            match op {
                UnaryOp::Plus => Ok(v),
                UnaryOp::Minus => match v {
                    SqlValue::TinyInt(x) => Ok(SqlValue::Int(-(x as i32))),
                    SqlValue::SmallInt(x) => Ok(SqlValue::SmallInt(-x)),
                    SqlValue::Int(x) => Ok(SqlValue::Int(-x)),
                    SqlValue::BigInt(x) => Ok(SqlValue::BigInt(-x)),
                    SqlValue::Real(x) => Ok(SqlValue::Real(-x)),
                    SqlValue::Float(x) => Ok(SqlValue::Float(-x)),
                    SqlValue::Decimal(d) => Ok(SqlValue::Decimal(SqlDecimal {
                        unscaled: -d.unscaled,
                        scale: d.scale,
                    })),
                    _ => Err(SqlError::internal("invalid unary minus operand")),
                },
                UnaryOp::Not => match v {
                    SqlValue::Bit(b) => Ok(SqlValue::Bit(!b)),
                    other => Ok(SqlValue::Bit(sql_as_i128(&other).is_none_or(|x| x == 0))),
                },
                UnaryOp::BitNot => {
                    if let Some(i) = sql_as_i128(&v) {
                        Ok(SqlValue::BigInt(!(i as i64)))
                    } else {
                        Ok(SqlValue::Null)
                    }
                }
            }
        }
        Expr::BinaryOp { op, left, right } => match op {
            BinaryOp::And => {
                let lv = eval_expr(left, row, schema, vars)?;
                let lb = match lv {
                    SqlValue::Bit(b) => Some(b),
                    SqlValue::Null => None,
                    _ => sql_as_i128(&lv).map(|x| x != 0),
                };
                if lb == Some(false) {
                    return Ok(SqlValue::Bit(false));
                }
                let rv = eval_expr(right, row, schema, vars)?;
                let rb = match rv {
                    SqlValue::Bit(b) => Some(b),
                    SqlValue::Null => None,
                    _ => sql_as_i128(&rv).map(|x| x != 0),
                };
                match (lb, rb) {
                    (Some(true), Some(true)) => Ok(SqlValue::Bit(true)),
                    (_, Some(false)) => Ok(SqlValue::Bit(false)),
                    _ => Ok(SqlValue::Null),
                }
            }
            BinaryOp::Or => {
                let lv = eval_expr(left, row, schema, vars)?;
                let lb = match lv {
                    SqlValue::Bit(b) => Some(b),
                    SqlValue::Null => None,
                    _ => sql_as_i128(&lv).map(|x| x != 0),
                };
                if lb == Some(true) {
                    return Ok(SqlValue::Bit(true));
                }
                let rv = eval_expr(right, row, schema, vars)?;
                let rb = match rv {
                    SqlValue::Bit(b) => Some(b),
                    SqlValue::Null => None,
                    _ => sql_as_i128(&rv).map(|x| x != 0),
                };
                match (lb, rb) {
                    (Some(false), Some(false)) => Ok(SqlValue::Bit(false)),
                    (_, Some(true)) => Ok(SqlValue::Bit(true)),
                    _ => Ok(SqlValue::Null),
                }
            }
            BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                let lv = eval_expr(left, row, schema, vars)?;
                let rv = eval_expr(right, row, schema, vars)?;
                if lv.is_null() || rv.is_null() {
                    return Ok(SqlValue::Null);
                }
                let collation = schema.comparison_collation(left, right);
                let ord = compare_sql_values(&lv, &rv, collation)?;
                let res = match op {
                    BinaryOp::Eq => ord == Ordering::Equal,
                    BinaryOp::Neq => ord != Ordering::Equal,
                    BinaryOp::Lt => ord == Ordering::Less,
                    BinaryOp::Le => ord != Ordering::Greater,
                    BinaryOp::Gt => ord == Ordering::Greater,
                    BinaryOp::Ge => ord != Ordering::Less,
                    _ => false,
                };
                Ok(SqlValue::Bit(res))
            }
            BinaryOp::Concat => {
                let lv = eval_expr(left, row, schema, vars)?;
                let rv = eval_expr(right, row, schema, vars)?;
                if lv.is_null() || rv.is_null() {
                    Ok(SqlValue::Null)
                } else {
                    Ok(SqlValue::String(format!(
                        "{}{}",
                        sql_as_string(&lv),
                        sql_as_string(&rv)
                    )))
                }
            }
            BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::Mul
            | BinaryOp::Div
            | BinaryOp::Mod
            | BinaryOp::BitAnd
            | BinaryOp::BitOr
            | BinaryOp::BitXor => {
                let lv = eval_expr(left, row, schema, vars)?;
                let rv = eval_expr(right, row, schema, vars)?;
                if lv.is_null() || rv.is_null() {
                    return Ok(SqlValue::Null);
                }
                if *op == BinaryOp::Add
                    && (matches!(lv, SqlValue::String(_)) || matches!(rv, SqlValue::String(_)))
                    && let (SqlValue::String(a), SqlValue::String(b)) = (&lv, &rv)
                {
                    return Ok(SqlValue::String(format!("{a}{b}")));
                }
                let suppress_div0 =
                    vars.arithignore() || (!vars.arithabort() && !vars.ansi_warnings());
                eval_numeric_binop(*op, &lv, &rv, suppress_div0)
            }
        },
        Expr::IsNull { expr, negated } => {
            let v = eval_expr(expr, row, schema, vars)?;
            Ok(SqlValue::Bit(if *negated { !v.is_null() } else { v.is_null() }))
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let lv = eval_expr(left, row, schema, vars)?;
            let rv = eval_expr(right, row, schema, vars)?;
            let same = match (lv.is_null(), rv.is_null()) {
                (true, true) => true,
                (true, false) | (false, true) => false,
                (false, false) => {
                    let collation = schema.comparison_collation(left, right);
                    compare_sql_values(&lv, &rv, collation)? == Ordering::Equal
                }
            };
            Ok(SqlValue::Bit(if *negated { same } else { !same }))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval_expr(expr, row, schema, vars)?;
            let l = eval_expr(low, row, schema, vars)?;
            let h = eval_expr(high, row, schema, vars)?;
            if v.is_null() || l.is_null() || h.is_null() {
                return Ok(SqlValue::Null);
            }
            let collation = schema.col_collation(expr);
            let inside = compare_sql_values(&v, &l, collation)? != Ordering::Less
                && compare_sql_values(&v, &h, collation)? != Ordering::Greater;
            Ok(SqlValue::Bit(if *negated { !inside } else { inside }))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval_expr(expr, row, schema, vars)?;
            if v.is_null() {
                return Ok(SqlValue::Null);
            }
            let collation = schema.col_collation(expr);
            let mut saw_null = false;
            for item in list {
                let iv = eval_expr(item, row, schema, vars)?;
                if iv.is_null() {
                    saw_null = true;
                } else if compare_sql_values(&v, &iv, collation)? == Ordering::Equal {
                    return Ok(SqlValue::Bit(!*negated));
                }
            }
            if saw_null {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::Bit(*negated))
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => {
            let v = eval_expr(expr, row, schema, vars)?;
            let p = eval_expr(pattern, row, schema, vars)?;
            if v.is_null() || p.is_null() {
                return Ok(SqlValue::Null);
            }
            let esc = match escape {
                Some(e) => {
                    let ev = eval_expr(e, row, schema, vars)?;
                    sql_as_string(&ev).chars().next()
                }
                None => None,
            };
            let s_val = sql_as_string(&v);
            let p_val = sql_as_string(&p);
            let collation = schema.comparison_collation(expr, pattern);
            let matched = pockettsql_types::util::like_collated(&s_val, &p_val, esc, collation);
            Ok(SqlValue::Bit(if *negated { !matched } else { matched }))
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(op_expr) = operand {
                let ov = eval_expr(op_expr, row, schema, vars)?;
                if !ov.is_null() {
                    let collation = schema.col_collation(op_expr);
                    for (w, t) in when_clauses {
                        let wv = eval_expr(w, row, schema, vars)?;
                        if !wv.is_null() && compare_sql_values(&ov, &wv, collation)? == Ordering::Equal {
                            return eval_expr(t, row, schema, vars);
                        }
                    }
                }
            } else {
                for (w, t) in when_clauses {
                    if eval_predicate(w, row, schema, vars)? {
                        return eval_expr(t, row, schema, vars);
                    }
                }
            }
            match else_clause {
                Some(el) => eval_expr(el, row, schema, vars),
                None => Ok(SqlValue::Null),
            }
        }
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        }
        | Expr::Convert {
            expr,
            sql_type,
            is_try,
            ..
        } => {
            let v = eval_expr(expr, row, schema, vars)?;
            if v.is_null() {
                return Ok(SqlValue::Null);
            }
            match cast_sql_value(&v, sql_type) {
                Ok(res) => Ok(res),
                Err(_) if *is_try => Ok(SqlValue::Null),
                Err(e) => Err(e),
            }
        }
        Expr::FunctionCall { name, args, .. } => {
            eval_scalar_function(&name.table_name().to_ascii_uppercase(), args, row, schema, vars)
        }
        other => Err(SqlError::internal(format!(
            "unsupported planner expression: {other:?}"
        ))),
    }
}

pub(super) fn eval_numeric_binop(
    op: BinaryOp,
    lv: &SqlValue,
    rv: &SqlValue,
    suppress_div0: bool,
) -> Result<SqlValue, SqlError> {
    if matches!(op, BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor) {
        let li = sql_as_i128(lv).ok_or_else(|| SqlError::internal("bitwise operand not int"))? as i64;
        let ri = sql_as_i128(rv).ok_or_else(|| SqlError::internal("bitwise operand not int"))? as i64;
        return Ok(SqlValue::BigInt(match op {
            BinaryOp::BitAnd => li & ri,
            BinaryOp::BitOr => li | ri,
            BinaryOp::BitXor => li ^ ri,
            _ => unreachable!(),
        }));
    }

    if let (Some(li), Some(ri)) = (sql_as_i128(lv), sql_as_i128(rv)) {
        if matches!(op, BinaryOp::Div | BinaryOp::Mod) && ri == 0 {
            if suppress_div0 {
                return Ok(SqlValue::Null);
            }
            return Err(SqlError::new(
                8134,
                16,
                1,
                "Divide by zero error encountered.",
            ));
        }
        let res = match op {
            BinaryOp::Add => li.wrapping_add(ri),
            BinaryOp::Sub => li.wrapping_sub(ri),
            BinaryOp::Mul => li.wrapping_mul(ri),
            BinaryOp::Div => li / ri,
            BinaryOp::Mod => li % ri,
            _ => unreachable!(),
        };
        return if matches!(lv, SqlValue::BigInt(_))
            || matches!(rv, SqlValue::BigInt(_))
            || res < i32::MIN as i128
            || res > i32::MAX as i128
        {
            Ok(SqlValue::BigInt(res as i64))
        } else {
            Ok(SqlValue::Int(res as i32))
        };
    }

    if let (Some(lf), Some(rf)) = (sql_as_f64(lv), sql_as_f64(rv)) {
        if matches!(op, BinaryOp::Div | BinaryOp::Mod) && rf == 0.0 {
            if suppress_div0 {
                return Ok(SqlValue::Null);
            }
            return Err(SqlError::new(
                8134,
                16,
                1,
                "Divide by zero error encountered.",
            ));
        }
        let res = match op {
            BinaryOp::Add => lf + rf,
            BinaryOp::Sub => lf - rf,
            BinaryOp::Mul => lf * rf,
            BinaryOp::Div => lf / rf,
            BinaryOp::Mod => lf % rf,
            _ => unreachable!(),
        };
        if let SqlValue::Decimal(d) = lv {
            let unscaled = (res * 10f64.powi(d.scale as i32)).round() as i128;
            return Ok(SqlValue::Decimal(SqlDecimal {
                unscaled,
                scale: d.scale,
            }));
        }
        if let SqlValue::Decimal(d) = rv {
            let unscaled = (res * 10f64.powi(d.scale as i32)).round() as i128;
            return Ok(SqlValue::Decimal(SqlDecimal {
                unscaled,
                scale: d.scale,
            }));
        }
        return Ok(SqlValue::Float(res));
    }

    Err(SqlError::internal("incompatible numeric operands"))
}

pub(super) fn unwrap_variant_ref(mut v: &SqlValue) -> &SqlValue {
    while let SqlValue::Variant { value, .. } = v {
        v = value.as_ref();
    }
    v
}

pub(super) fn coerce_to_guid(v: &SqlValue) -> Option<SqlValue> {
    match unwrap_variant_ref(v) {
        SqlValue::Guid(g) => Some(SqlValue::Guid(*g)),
        SqlValue::String(s) => pockettsql_types::parse_guid_str(s).ok().map(SqlValue::Guid),
        SqlValue::Binary(b) if b.len() == 16 => {
            let mut arr = [0u8; 16];
            arr.copy_from_slice(b);
            Some(SqlValue::Guid(arr))
        }
        _ => None,
    }
}

pub(super) fn coerce_string_for_target(str_val: &SqlValue, target: &SqlValue) -> Result<SqlValue, SqlError> {
    let target_u = unwrap_variant_ref(target);
    let s_raw = match unwrap_variant_ref(str_val) {
        SqlValue::String(s) => s.as_str(),
        other => return Ok(other.clone()),
    };
    match target_u {
        SqlValue::Guid(_) => cast_sql_value(str_val, &SqlType::UniqueIdentifier),
        SqlValue::DateTimeOffset { .. } => cast_sql_value(str_val, &SqlType::DateTimeOffset(7)),
        SqlValue::DateTime2(_) => cast_sql_value(str_val, &SqlType::DateTime2(7)),
        SqlValue::Date(_) => cast_sql_value(str_val, &SqlType::Date),
        SqlValue::Bit(_) => cast_sql_value(str_val, &SqlType::Bit),
        SqlValue::TinyInt(_)
        | SqlValue::SmallInt(_)
        | SqlValue::Int(_)
        | SqlValue::BigInt(_) => {
            let t = s_raw.trim();
            if t.contains('.') || t.contains('e') || t.contains('E') {
                cast_sql_value(str_val, &SqlType::Float)
            } else {
                cast_sql_value(str_val, &SqlType::BigInt)
                    .or_else(|_| cast_sql_value(str_val, &SqlType::Float))
            }
        }
        SqlValue::Decimal(_) => {
            let t = s_raw.trim();
            if t.contains('e') || t.contains('E') {
                cast_sql_value(str_val, &SqlType::Float)
            } else {
                cast_sql_value(
                    str_val,
                    &SqlType::Decimal {
                        precision: 38,
                        scale: 10,
                    },
                )
            }
        }
        SqlValue::Real(_) | SqlValue::Float(_) => cast_sql_value(str_val, &SqlType::Float),
        _ => Ok(str_val.clone()),
    }
}

pub(super) fn compare_sql_values(lv: &SqlValue, rv: &SqlValue, collation: Collation) -> Result<Ordering, SqlError> {
    let lu = unwrap_variant_ref(lv);
    let ru = unwrap_variant_ref(rv);
    match (lu, ru) {
        (SqlValue::String(_), other) if !matches!(other, SqlValue::String(_) | SqlValue::Null) => {
            let coerced = coerce_string_for_target(lu, other)?;
            Ok(SqlKey::from_sql_value(&coerced, collation).cmp(&SqlKey::from_sql_value(other, collation)))
        }
        (other, SqlValue::String(_)) if !matches!(other, SqlValue::String(_) | SqlValue::Null) => {
            let coerced = coerce_string_for_target(ru, other)?;
            Ok(SqlKey::from_sql_value(other, collation).cmp(&SqlKey::from_sql_value(&coerced, collation)))
        }
        _ => Ok(SqlKey::from_sql_value(lu, collation).cmp(&SqlKey::from_sql_value(ru, collation))),
    }
}

pub(super) fn cast_sql_value(v: &SqlValue, ty: &SqlType) -> Result<SqlValue, SqlError> {
    match ty {
        SqlType::Bit => {
            if let Some(i) = sql_as_i128(v) {
                Ok(SqlValue::Bit(i != 0))
            } else {
                Ok(SqlValue::Bit(sql_as_string(v).trim().eq_ignore_ascii_case("true")))
            }
        }
        SqlType::TinyInt => sql_as_i128(v)
            .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
            .map(|i| SqlValue::TinyInt(i as u8))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::SmallInt => sql_as_i128(v)
            .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
            .map(|i| SqlValue::SmallInt(i as i16))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Int => sql_as_i128(v)
            .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
            .map(|i| SqlValue::Int(i as i32))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::BigInt => sql_as_i128(v)
            .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
            .map(|i| SqlValue::BigInt(i as i64))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Real => sql_as_f64(v)
            .map(|f| SqlValue::Real(f as f32))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Float => sql_as_f64(v)
            .map(SqlValue::Float)
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Decimal { scale, .. } => sql_as_f64(v)
            .map(|f| {
                let s = (*scale).min(SqlDecimal::MAX_PRECISION);
                let u = (f * 10f64.powi(s as i32)).round() as i128;
                SqlValue::Decimal(SqlDecimal { unscaled: u, scale: s })
            })
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Money | SqlType::SmallMoney => sql_as_f64(v)
            .map(|f| {
                let s = 4u8;
                let u = (f * 10_000.0).round() as i128;
                SqlValue::Decimal(SqlDecimal { unscaled: u, scale: s })
            })
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Date => match v {
            SqlValue::Date(d) => Ok(SqlValue::Date(*d)),
            SqlValue::DateTime2(dt) => Ok(SqlValue::Date(dt.date())),
            SqlValue::DateTimeOffset { dt, .. } => Ok(SqlValue::Date(dt.date())),
            SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Real(_)
            | SqlValue::Float(_)
            | SqlValue::Decimal(_) => {
                let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
                let days = sql_as_i128(v)
                    .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
                    .unwrap_or(0) as i64;
                let delta = chrono::Duration::try_days(days)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'date' column caused an overflow."))?;
                epoch
                    .checked_add_signed(delta)
                    .map(SqlValue::Date)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'date' column caused an overflow."))
            }
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::Date(
                        chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
                    ))
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| SqlValue::Date(dt.date()))
                        .ok_or_else(|| SqlError::conversion_failed(s, "date"))
                }
            }
            _ => Err(SqlError::internal("cast error to date")),
        },
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => match v {
            SqlValue::Date(d) => Ok(SqlValue::DateTime2(d.and_hms_opt(0, 0, 0).unwrap())),
            SqlValue::DateTime2(dt) => Ok(SqlValue::DateTime2(*dt)),
            SqlValue::DateTimeOffset { dt, .. } => Ok(SqlValue::DateTime2(*dt)),
            SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Real(_)
            | SqlValue::Float(_)
            | SqlValue::Decimal(_) => {
                let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap();
                let ms = sql_as_f64(v)
                    .map(|f| f * 86_400_000.0)
                    .filter(|f| f.is_finite() && *f >= (i64::MIN as f64) && *f <= (i64::MAX as f64))
                    .map(|f| f.round() as i64)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetime' column caused an overflow."))?;
                let delta = chrono::Duration::try_milliseconds(ms)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetime' column caused an overflow."))?;
                epoch
                    .checked_add_signed(delta)
                    .map(SqlValue::DateTime2)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetime' column caused an overflow."))
            }
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::DateTime2(
                        chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap(),
                    ))
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| SqlValue::DateTime2(dt))
                        .ok_or_else(|| SqlError::conversion_failed(s, "datetime"))
                }
            }
            _ => Err(SqlError::internal("cast error to datetime")),
        },
        SqlType::DateTimeOffset(_) => match v {
            SqlValue::Date(d) => Ok(SqlValue::DateTimeOffset {
                dt: d.and_hms_opt(0, 0, 0).unwrap(),
                offset_minutes: 0,
            }),
            SqlValue::DateTime2(dt) => Ok(SqlValue::DateTimeOffset {
                dt: *dt,
                offset_minutes: 0,
            }),
            SqlValue::DateTimeOffset { dt, offset_minutes } => Ok(SqlValue::DateTimeOffset {
                dt: *dt,
                offset_minutes: *offset_minutes,
            }),
            SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Real(_)
            | SqlValue::Float(_)
            | SqlValue::Decimal(_) => {
                let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap();
                let ms = sql_as_f64(v)
                    .map(|f| f * 86_400_000.0)
                    .filter(|f| f.is_finite() && *f >= (i64::MIN as f64) && *f <= (i64::MAX as f64))
                    .map(|f| f.round() as i64)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetimeoffset' column caused an overflow."))?;
                let delta = chrono::Duration::try_milliseconds(ms)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetimeoffset' column caused an overflow."))?;
                let dt = epoch
                    .checked_add_signed(delta)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetimeoffset' column caused an overflow."))?;
                Ok(SqlValue::DateTimeOffset {
                    dt,
                    offset_minutes: 0,
                })
            }
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::DateTimeOffset {
                        dt: chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap(),
                        offset_minutes: 0,
                    })
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, offset_minutes)| SqlValue::DateTimeOffset { dt, offset_minutes })
                        .ok_or_else(|| SqlError::conversion_failed(s, "datetimeoffset"))
                }
            }
            _ => Err(SqlError::internal("cast error to datetimeoffset")),
        },
        SqlType::Time(scale) => {
            let dt = match v {
                SqlValue::DateTime2(dt) => *dt,
                SqlValue::DateTimeOffset { dt, .. } => *dt,
                SqlValue::String(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap()
                    } else {
                        pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                            .map(|(dt, _)| dt)
                            .ok_or_else(|| SqlError::conversion_failed(s, "time"))?
                    }
                }
                _ => return Err(SqlError::internal("cast error to time")),
            };
            let fmt = if *scale == 0 { "%H:%M:%S" } else { "%H:%M:%S%.3f" };
            Ok(SqlValue::String(dt.format(fmt).to_string()))
        }
        SqlType::UniqueIdentifier => match v {
            SqlValue::Guid(g) => Ok(SqlValue::Guid(*g)),
            SqlValue::String(s) => pockettsql_types::parse_guid_str(s).map(SqlValue::Guid),
            SqlValue::Binary(b) if b.len() == 16 => {
                let mut arr = [0u8; 16];
                arr.copy_from_slice(b);
                Ok(SqlValue::Guid(arr))
            }
            _ => Err(SqlError::internal("cast error to uniqueidentifier")),
        },
        SqlType::Char(_)
        | SqlType::VarChar(_)
        | SqlType::NChar(_)
        | SqlType::NVarChar(_) => Ok(SqlValue::String(sql_as_string(v))),
        _ => Err(SqlError::internal("unsupported planner cast target")),
    }
}

pub(super) fn eval_scalar_function(
    fn_upper: &str,
    args: &[FunctionArg],
    row: &[SqlValue],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<SqlValue, SqlError> {
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        match a {
            FunctionArg::Star => vals.push(SqlValue::Int(1)),
            FunctionArg::Expr(e) => vals.push(eval_expr(e, row, schema, vars)?),
        }
    }

    match fn_upper {
        "COALESCE" => Ok(vals.into_iter().find(|v| !v.is_null()).unwrap_or(SqlValue::Null)),
        "ISNULL" => {
            if vals.len() >= 2 && !vals[0].is_null() {
                Ok(vals[0].clone())
            } else if vals.len() >= 2 {
                Ok(vals[1].clone())
            } else {
                Ok(SqlValue::Null)
            }
        }
        "NULLIF" => {
            let collation = match args {
                [FunctionArg::Expr(a), FunctionArg::Expr(b)] => schema.comparison_collation(a,b),
                _ => Collation::default(),
            };
            if vals.len() >= 2
                && !vals[0].is_null()
                && !vals[1].is_null()
                && SqlKey::from_sql_value(&vals[0], collation) == SqlKey::from_sql_value(&vals[1], collation)
            {
                Ok(SqlValue::Null)
            } else {
                Ok(vals.into_iter().next().unwrap_or(SqlValue::Null))
            }
        }
        "IIF" => {
            if let Some(FunctionArg::Expr(cond_e)) = args.first()
                && vals.len() >= 3
            {
                if eval_predicate(cond_e, row, schema, vars)? {
                    Ok(vals[1].clone())
                } else {
                    Ok(vals[2].clone())
                }
            } else {
                Ok(SqlValue::Null)
            }
        }
        "LEN" => {
            let Some(FunctionArg::Expr(input)) = args.first() else {
                return Err(SqlError::new(174, 15, 1, "LEN requires 1 argument."));
            };
            let slot = schema.resolve_slot(input).ok_or_else(|| SqlError::internal("Unresolved LEN input"))?;
            let col = &schema.cols[slot];
            let n = match &vals[0] {
                SqlValue::Null => return Ok(SqlValue::Null),
                SqlValue::String(s) => col.collation.text_len(s),
                SqlValue::Binary(b) => pockettsql_types::util::binary_len(b),
                v => col.collation.text_len(&sql_as_string(v)),
            };
            col.sql_type.length_value(n)
        }
        "DATALENGTH" => {
            let Some(FunctionArg::Expr(input)) = args.first() else {
                return Err(SqlError::new(174, 15, 1, "DATALENGTH requires 1 argument."));
            };
            let slot = schema.resolve_slot(input).ok_or_else(|| SqlError::internal("Unresolved DATALENGTH input"))?;
            let col = &schema.cols[slot];
            let ty = &col.sql_type;
            if vals[0].is_null() { return Ok(SqlValue::Null); }
            if let Some(bytes) = ty.scalar_storage_bytes() {
                return Ok(SqlValue::Int(i32::from(bytes)));
            }
            let bytes = match &vals[0] {
                SqlValue::String(s) if matches!(ty, SqlType::VarChar(_) | SqlType::Char(_)) => col.collation.varchar_bytes(s),
                SqlValue::String(s) => s.encode_utf16().count().checked_mul(2)
                    .ok_or_else(|| SqlError::arithmetic_overflow("DATALENGTH"))?,
                SqlValue::Binary(b) => b.len(),
                _ => return Err(SqlError::internal("Unsupported DATALENGTH input")),
            };
            ty.length_value(bytes)
        }
        "UPPER" | "LOWER" => match (args.first(), vals.first()) {
            (Some(FunctionArg::Expr(e)), Some(v)) if !v.is_null() => {
                let converted;
                let text = if let SqlValue::String(s) = v {
                    s
                } else {
                    converted = sql_as_string(v);
                    &converted
                };
                Ok(SqlValue::String(schema.col_collation(e).map_case(text, fn_upper == "UPPER")))
            }
            _ => Ok(SqlValue::Null),
        },
        "TRIM" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::String(sql_as_string(v).trim().to_string())),
            _ => Ok(SqlValue::Null),
        },
        "LTRIM" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::String(sql_as_string(v).trim_start().to_string())),
            _ => Ok(SqlValue::Null),
        },
        "RTRIM" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::String(sql_as_string(v).trim_end().to_string())),
            _ => Ok(SqlValue::Null),
        },
        "LEFT" => {
            if vals.len() >= 2 && !vals[0].is_null() && !vals[1].is_null() {
                let s = sql_as_string(&vals[0]);
                let n = sql_as_i128(&vals[1]).unwrap_or(0).max(0) as usize;
                Ok(SqlValue::String(s.chars().take(n).collect()))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "RIGHT" => {
            if vals.len() >= 2 && !vals[0].is_null() && !vals[1].is_null() {
                let s = sql_as_string(&vals[0]);
                let n = sql_as_i128(&vals[1]).unwrap_or(0).max(0) as usize;
                let total = s.chars().count();
                Ok(SqlValue::String(s.chars().skip(total.saturating_sub(n)).collect()))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "SUBSTRING" => {
            if vals.len() >= 3 && !vals[0].is_null() && !vals[1].is_null() && !vals[2].is_null() {
                let s = sql_as_string(&vals[0]);
                let start_1 = sql_as_i128(&vals[1]).unwrap_or(1);
                let len = sql_as_i128(&vals[2]).unwrap_or(0).max(0);
                let zero_idx = (start_1 - 1).max(0) as usize;
                let eff_len = (len - (1 - start_1).max(0)).max(0) as usize;
                Ok(SqlValue::String(s.chars().skip(zero_idx).take(eff_len).collect()))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "REPLACE" => {
            if vals.iter().any(SqlValue::is_null) {
                return Ok(SqlValue::Null);
            }
            let [FunctionArg::Expr(source), FunctionArg::Expr(Expr::String { is_unicode: pat, .. }),
                FunctionArg::Expr(Expr::String { is_unicode: to, .. })] = args else {
                return Err(SqlError::internal("Unresolved REPLACE arguments"));
            };
            let slot = schema.resolve_slot(source)
                .ok_or_else(|| SqlError::internal("Unresolved REPLACE source"))?;
            let column = &schema.cols[slot];
            let literal = |unicode| if unicode { SqlType::NVarChar(None) } else { SqlType::VarChar(None) };
            let ty = column.sql_type.replace_result(&literal(*pat), &literal(*to));
            let [text, pattern, replacement] = [0, 1, 2].map(|i| sql_as_string(&vals[i]));
            Ok(SqlValue::String(pockettsql_types::util::replace_text(
                &text, &pattern, &replacement, column.collation, &ty,
            )))
        }
        "CHARINDEX" => {
            if vals.iter().any(SqlValue::is_null) {
                return Ok(SqlValue::Null);
            }
            let Some(FunctionArg::Expr(source)) = args.get(1) else {
                return Err(SqlError::new(174, 15, 1, "CHARINDEX requires 2 or 3 arguments."));
            };
            let slot = schema.resolve_slot(source)
                .ok_or_else(|| SqlError::internal("Unresolved CHARINDEX source"))?;
            let start = match vals.get(2) {
                None => 1,
                Some(v) => sql_as_i128(v).and_then(|n| i64::try_from(n).ok())
                    .ok_or_else(|| SqlError::conversion_failed(&sql_as_string(v), "bigint"))?,
            };
            let coll = schema.cols[slot].collation;
            let pos = match (&vals[0], &vals[1]) {
                (SqlValue::Binary(a), SqlValue::Binary(b)) => pockettsql_types::util::binary_index(a, b, start),
                (SqlValue::String(a), SqlValue::String(b)) => pockettsql_types::util::charindex(a, b, start, coll),
                (a, b) => pockettsql_types::util::charindex(&sql_as_string(a), &sql_as_string(b), start, coll),
            };
            schema.cols[slot].sql_type.length_value(pos)
        }
        "CONCAT" => {
            let mut s = String::new();
            for v in vals {
                if !v.is_null() {
                    s.push_str(&sql_as_string(&v));
                }
            }
            Ok(SqlValue::String(s))
        }
        "CONCAT_WS" => {
            let Some(sep_val) = vals.first() else {
                return Ok(SqlValue::String(String::new()));
            };
            if sep_val.is_null() {
                return Ok(SqlValue::Null);
            }
            let sep = sql_as_string(sep_val);
            let parts: Vec<String> = vals
                .iter()
                .skip(1)
                .filter(|v| !v.is_null())
                .map(sql_as_string)
                .collect();
            Ok(SqlValue::String(parts.join(&sep)))
        }
        "ABS" => match vals.first() {
            Some(SqlValue::Int(x)) => Ok(SqlValue::Int(x.abs())),
            Some(SqlValue::BigInt(x)) => Ok(SqlValue::BigInt(x.abs())),
            Some(SqlValue::Decimal(d)) => Ok(SqlValue::Decimal(SqlDecimal {
                unscaled: d.unscaled.abs(),
                scale: d.scale,
            })),
            Some(v) if !v.is_null() => Ok(SqlValue::Float(sql_as_f64(v).unwrap_or(0.0).abs())),
            _ => Ok(SqlValue::Null),
        },
        "FLOOR" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::Float(sql_as_f64(v).unwrap_or(0.0).floor())),
            _ => Ok(SqlValue::Null),
        },
        "CEILING" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::Float(sql_as_f64(v).unwrap_or(0.0).ceil())),
            _ => Ok(SqlValue::Null),
        },
        "ROUND" => {
            if vals.len() >= 2 && !vals[0].is_null() && !vals[1].is_null() {
                let x = sql_as_f64(&vals[0]).unwrap_or(0.0);
                let digits = sql_as_i128(&vals[1]).unwrap_or(0) as i32;
                let factor = 10f64.powi(digits);
                Ok(SqlValue::Float((x * factor).round() / factor))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "SIGN" => match vals.first() {
            Some(v) if !v.is_null() => {
                let f = sql_as_f64(v).unwrap_or(0.0);
                Ok(SqlValue::Int(if f > 0.0 { 1 } else if f < 0.0 { -1 } else { 0 }))
            }
            _ => Ok(SqlValue::Null),
        },
        "POWER" => {
            if vals.len() >= 2 && !vals[0].is_null() && !vals[1].is_null() {
                let a = sql_as_f64(&vals[0]).unwrap_or(0.0);
                let b = sql_as_f64(&vals[1]).unwrap_or(0.0);
                Ok(SqlValue::Float(a.powf(b)))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "SQRT" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::Float(sql_as_f64(v).unwrap_or(0.0).sqrt())),
            _ => Ok(SqlValue::Null),
        },
        "YEAR" => match vals.first() {
            Some(SqlValue::Date(d)) => Ok(SqlValue::Int(d.year())),
            Some(SqlValue::DateTime2(dt)) => Ok(SqlValue::Int(dt.year())),
            Some(SqlValue::DateTimeOffset { dt, .. }) => Ok(SqlValue::Int(dt.year())),
            Some(SqlValue::Null) | None => Ok(SqlValue::Null),
            Some(other) => {
                let s = sql_as_string(other);
                if let Ok(d) = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                    Ok(SqlValue::Int(d.year()))
                } else {
                    Ok(SqlValue::Null)
                }
            }
        },
        "MONTH" => match vals.first() {
            Some(SqlValue::Date(d)) => Ok(SqlValue::Int(d.month() as i32)),
            Some(SqlValue::DateTime2(dt)) => Ok(SqlValue::Int(dt.month() as i32)),
            Some(SqlValue::DateTimeOffset { dt, .. }) => Ok(SqlValue::Int(dt.month() as i32)),
            Some(SqlValue::Null) | None => Ok(SqlValue::Null),
            Some(other) => {
                let s = sql_as_string(other);
                if let Ok(d) = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                    Ok(SqlValue::Int(d.month() as i32))
                } else {
                    Ok(SqlValue::Null)
                }
            }
        },
        "DAY" => match vals.first() {
            Some(SqlValue::Date(d)) => Ok(SqlValue::Int(d.day() as i32)),
            Some(SqlValue::DateTime2(dt)) => Ok(SqlValue::Int(dt.day() as i32)),
            Some(SqlValue::DateTimeOffset { dt, .. }) => Ok(SqlValue::Int(dt.day() as i32)),
            Some(SqlValue::Null) | None => Ok(SqlValue::Null),
            Some(other) => {
                let s = sql_as_string(other);
                if let Ok(d) = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                    Ok(SqlValue::Int(d.day() as i32))
                } else {
                    Ok(SqlValue::Null)
                }
            }
        },
        _ => Err(SqlError::internal(format!(
            "unsupported planner scalar function: {fn_upper}"
        ))),
    }
}
