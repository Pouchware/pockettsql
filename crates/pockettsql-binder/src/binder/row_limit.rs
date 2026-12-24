//! TOP, OFFSET and FETCH: which values may set the number of rows.
use pockettsql_parser::{BinaryOp, Expr, TopClause, UnaryOp};
use pockettsql_types::{SqlError, SqlType};

use crate::expr::{BoundExpr, known_int};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RowLimit {
    Top,
    Percent,
    Offset,
    Fetch,
}

impl From<&TopClause> for RowLimit {
    fn from(top: &TopClause) -> Self {
        if top.percent { Self::Percent } else { Self::Top }
    }
}

/// An expression that is NULL whatever the data holds.
fn always_null(expr: &Expr) -> bool {
    match expr {
        Expr::Null => true,
        Expr::Cast { expr, .. } | Expr::Convert { expr, .. } | Expr::Unary { op: UnaryOp::Minus | UnaryOp::Plus, expr } => always_null(expr),
        Expr::BinaryOp { op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod, left, right } =>
            always_null(left) || always_null(right),
        _ => false,
    }
}

fn percent_constant(expr: &Expr) -> Option<f64> {
    match expr {
        Expr::Int(n) | Expr::Float(n) => n.to_string().parse().ok(),
        Expr::Unary { op: UnaryOp::Minus, expr } => percent_constant(expr).map(|n| -n),
        Expr::Unary { op: UnaryOp::Plus, expr } => percent_constant(expr),
        _ => None,
    }
}

impl RowLimit {
    fn not_integer(self) -> SqlError {
        if self == Self::Offset {
            SqlError::new(10743, 15, 1, "The number of rows provided for a OFFSET clause must be an integer.")
        } else {
            SqlError::new(1060, 15, 1, "The number of rows provided for a TOP or FETCH clauses row count parameter must be an integer.")
        }
    }

    /// The server refuses a wrong type or constant when it compiles the
    /// statement. Other values are checked when the statement runs.
    pub fn check(self, expr: &Expr, value: BoundExpr) -> Result<String, SqlError> {
        let ty = &value.sql_type;
        if self == Self::Percent {
            if always_null(expr) {
                return Err(SqlError::new(1014, 15, 1, "A TOP or FETCH clause contains an invalid value."));
            }
            if *ty == SqlType::SqlVariant {
                return Err(SqlError::implicit_variant("float"));
            }
            ty.validate_assignment_pair(&SqlType::Float)?;
            if percent_constant(expr).is_some_and(|n| !(0.0..=100.0).contains(&n)) {
                return Err(SqlError::new(1031, 15, 1, "Percent values must be between 0 and 100."));
            }
            return Ok(if ty.is_string() { format!("tsql_convert('FLOAT', {}, 0, 0)", value.sql) } else { value.sql });
        }
        let computed = matches!(ty, SqlType::Decimal { scale: 0, .. } | SqlType::Numeric { scale: 0, .. })
            && match expr {
                Expr::Int(n) => n.parse::<i64>().is_ok(),
                _ => matches!(expr, Expr::FunctionCall { .. }),
            };
        if always_null(expr) || *ty == SqlType::Bit || !(ty.is_integer() || computed) {
            return Err(self.not_integer());
        }
        match (self, known_int(expr)) {
            (Self::Offset, Some(..0)) => Err(SqlError::new(10742, 15, 1, "The offset specified in a OFFSET clause may not be negative.")),
            (Self::Fetch, Some(..=0)) => Err(SqlError::new(10744, 15, 1, "The number of rows provided for a FETCH clause must be greater then zero.")),
            (_, Some(..0)) => Err(SqlError::new(127, 15, 1, "A TOP N or FETCH rowcount value may not be negative.")),
            _ if computed => Ok(format!("tsql_convert('BIGINT', {}, 0, 0)", value.sql)),
            _ => Ok(value.sql),
        }
    }
}
