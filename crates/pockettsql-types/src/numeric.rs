//! Checked conversions for typed parameters, assignments and result cells.
//! The binder decides the target type. Storage and wire paths must not infer it again.
use crate::{SqlDecimal, SqlError, SqlType, SqlValue};

/// ARITHIGNORE affects diagnostics. It cannot override an aborting
/// arithmetic policy selected by ANSI_WARNINGS or ARITHABORT.
pub fn arithmetic_returns_null(ansi_warnings: bool, arithabort: bool) -> bool {
    !ansi_warnings && !arithabort
}

/// SQL Server checks the quotient even when only the remainder is used.
pub fn integer_div_rem(a: i64, b: i64, wide: bool, remainder: bool) -> Result<i64, SqlError> {
    if b == 0 { return Err(SqlError::divide_by_zero()); }
    let q = a.checked_div(b).ok_or_else(|| overflow(&SqlType::BigInt))?;
    if !wide && i32::try_from(q).is_err() { return Err(overflow(&SqlType::Int)); }
    Ok(if remainder { a % b } else { q })
}

fn overflow(ty: &SqlType) -> SqlError {
    let name = ty.sql_server_name();
    match ty {
        SqlType::TinyInt | SqlType::SmallInt => SqlError::new(
            220,
            16,
            if *ty == SqlType::TinyInt { 2 } else { 1 },
            format!("Arithmetic overflow error for data type {name}."),
        ),
        _ => SqlError::arithmetic_overflow(format!(
            "Arithmetic overflow error converting expression to data type {name}."
        )),
    }
}

impl SqlType {
    /// Character input uses a signed INT accumulator for the narrow types.
    /// An overflow of that accumulator wins over later malformed characters,
    /// but narrowing to SMALLINT or TINYINT happens after syntax validation.
    pub fn parse_integer_text(&self, text: &str) -> Result<i64, SqlError> {
        self.parse_integer_text_from(text, true)
    }

    pub fn parse_integer_text_from(&self, text: &str, unicode: bool) -> Result<i64, SqlError> {
        let source = if unicode { "nvarchar" } else { "varchar" };
        let range_error = || match self {
            Self::TinyInt | Self::SmallInt => SqlError::new(244, 16,
                if *self == Self::TinyInt { 1 } else { 2 },
                format!("The conversion of the {source} value '{text}' overflowed an INT{} column. Use a larger integer column.", if *self == Self::TinyInt { 1 } else { 2 })),
            Self::Int => SqlError::new(248, 16, 1,
                format!("The conversion of the {source} value '{text}' overflowed an int column.")),
            _ => overflow(self),
        };
        let invalid = || if *self == Self::BigInt {
            SqlError::new(8114, 16, 5, format!("Error converting data type {source} to bigint."))
        } else {
            SqlError::new(245, 16, 1, format!("Conversion failed when converting the {source} value '{text}' to data type {}.", self.sql_server_name()))
        };
        // SQL Server accepts ASCII spaces here, including after the sign.
        let trimmed = text.trim_matches(' ');
        let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed).trim_start_matches(' ');
        let negative = trimmed.starts_with('-');
        let mut value = 0i64;
        for byte in digits.bytes() {
            if !byte.is_ascii_digit() {
                return Err(invalid());
            }
            let digit = i64::from(byte - b'0');
            value = value.checked_mul(10)
                .and_then(|v| if negative { v.checked_sub(digit) } else { v.checked_add(digit) })
                .ok_or_else(range_error)?;
            if *self != Self::BigInt && i32::try_from(value).is_err() {
                return Err(range_error());
            }
        }
        if self.accepts_integer_storage(value) { Ok(value) } else { Err(range_error()) }
    }


    /// A storage identity only when the entire source domain fits and
    /// no BIT normalization, rounding or session-dependent error is possible.
    pub fn widens_integer_to(&self, target: &Self) -> bool {
        match target {
            Self::BigInt => self.is_integer(),
            Self::Int => matches!(self, Self::Bit | Self::TinyInt | Self::SmallInt | Self::Int),
            Self::SmallInt => matches!(self, Self::Bit | Self::TinyInt | Self::SmallInt),
            Self::TinyInt => matches!(self, Self::Bit | Self::TinyInt),
            _ => false,
        }
    }

    /// Whether a physical i64 can be passed through unchanged. BIT requires
    /// normalization, so only canonical 0 and 1 qualify.
    #[inline(always)]
    pub fn accepts_integer_storage(&self, v: i64) -> bool {
        match self {
            Self::TinyInt => u8::try_from(v).is_ok(),
            Self::SmallInt => i16::try_from(v).is_ok(),
            Self::Int | Self::Null => i32::try_from(v).is_ok(),
            Self::BigInt => true,
            Self::Bit => matches!(v, 0 | 1),
            _ => false,
        }
    }

    #[inline]
    pub fn checked_integer(&self, v: i64) -> Result<SqlValue, SqlError> {
        if *self == Self::Bit {
            return Ok(SqlValue::Bit(v != 0));
        }
        if !self.accepts_integer_storage(v) {
            return Err(match self {
                Self::TinyInt | Self::SmallInt => SqlError::new(220, 16, if *self == Self::TinyInt { 2 } else { 1 }, format!(
                    "Arithmetic overflow error for data type {}, value = {v}.", self.sql_server_name())),
                _ => overflow(self),
            });
        }
        Ok(match self {
            Self::TinyInt => SqlValue::TinyInt(v as u8),
            Self::SmallInt => SqlValue::SmallInt(v as i16),
            Self::Int | Self::Null => SqlValue::Int(v as i32),
            Self::BigInt => SqlValue::BigInt(v),
            _ => return Err(SqlError::conversion_failed(&v.to_string(), self.sql_server_name())),
        })
    }

    /// Check before execution, even for an empty input or a constant NULL.
    pub fn accepts_aggregate(&self, operation: &str) -> bool {
        if operation.eq_ignore_ascii_case("SUM") || operation.eq_ignore_ascii_case("AVG") {
            (self.is_numeric() && *self != Self::Bit) || *self == Self::Null
        } else if operation.eq_ignore_ascii_case("MIN") || operation.eq_ignore_ascii_case("MAX") {
            !matches!(self, Self::Bit | Self::Xml | Self::Text | Self::NText | Self::Image)
        } else {
            true
        }
    }

    /// SQL Server SUM and AVG share promotions except for fixed-point scale.
    pub fn sum_or_average_type(&self, average: bool) -> Self {
        match self {
            Self::TinyInt | Self::SmallInt => Self::Int,
            Self::SmallMoney => Self::Money,
            Self::Real => Self::Float,
            Self::Numeric { scale, .. } | Self::Decimal { scale, .. } =>
                self.with_decimal_shape(38, if average { (*scale).max(6) } else { *scale }),
            _ => self.clone(),
        }
    }

    pub fn checked_decimal(&self, value: SqlDecimal) -> Result<SqlDecimal, SqlError> {
        let (_, scale) = self.precision_and_scale();
        let d = value.rescale(scale as u8)?;
        let fits = match self {
            Self::Decimal { precision, .. } | Self::Numeric { precision, .. } if (1..=38).contains(precision) => {
                d.unscaled.unsigned_abs() < 10_u128.pow(u32::from(*precision))
            }
            Self::SmallMoney => i32::try_from(d.unscaled).is_ok(),
            Self::Money => i64::try_from(d.unscaled).is_ok(),
            _ => false,
        };
        if fits { Ok(d) } else { Err(overflow(self)) }
    }
}

/// A float that is read from text. The server takes a number that is too
/// small for the usual form as zero.
pub(crate) fn normal(f: f64) -> f64 {
    if f.is_subnormal() { 0.0_f64.copysign(f) } else { f }
}

impl SqlValue {
    /// Resolve the SQL token before choosing a physical representation.
    /// Only scientific notation is approximate. Whole numbers outside
    /// INT use minimum-precision decimal even when they fit in an i64.
    pub fn numeric_literal(text: &str) -> Result<(SqlType, Self), SqlError> {
        if let Ok(n) = text.parse::<i32>() {
            return Ok((SqlType::Int, Self::Int(n)));
        }
        if text.contains(['e', 'E']) {
            let f = text.parse::<f64>().map_err(|_| SqlError::conversion_failed(text, "float"))?;
            if !f.is_finite() { return Err(overflow(&SqlType::Float)); }
            return Ok((SqlType::Float, Self::Float(normal(f))));
        }
        let d = SqlDecimal::parse(text)?;
        let digits = d.unscaled.unsigned_abs().checked_ilog10().unwrap_or(0) + 1;
        let precision = u8::try_from(digits).ok().filter(|p| *p <= SqlDecimal::MAX_PRECISION)
            .ok_or_else(|| SqlError::arithmetic_overflow("Numeric literal exceeds precision 38."))?;
        Ok((SqlType::Numeric { precision: precision.max(d.scale), scale: d.scale }, Self::Decimal(d)))
    }

    pub fn coerce_numeric(&self, target: &SqlType) -> Result<Self, SqlError> {
        if self.is_null() {
            return Ok(Self::Null);
        }
        if *target == SqlType::Bit {
            return self.as_bool().map(|v| v.map_or(Self::Null, Self::Bit));
        }
        if target.is_integer() || *target == SqlType::Null {
            if let Self::String(text) = self && target.is_integer() {
                return target.checked_integer(target.parse_integer_text(text)?);
            }
            return match self.as_i64()? {
                Some(i) => target.checked_integer(i),
                None => Ok(Self::Null),
            };
        }
        if target.is_decimal() {
            let decimal = match self {
                Self::Decimal(d) => *d,
                Self::TinyInt(_)
                | Self::SmallInt(_)
                | Self::Int(_)
                | Self::BigInt(_)
                | Self::Bit(_) => {
                    SqlDecimal::from_i64(self.as_i64()?.ok_or_else(|| overflow(target))?)
                }
                Self::String(s) if matches!(target, SqlType::SmallMoney | SqlType::Money) => {
                    SqlDecimal::parse_money(s, *target == SqlType::SmallMoney)?
                }
                Self::String(s) => SqlDecimal::parse(s)?,
                other => SqlDecimal::parse(&other.to_display_string())?,
            };
            return target.checked_decimal(decimal).map(Self::Decimal).map_err(|mut error| {
                if error.number == 8115 && matches!(target, SqlType::Decimal { .. } | SqlType::Numeric { .. }) {
                    error.state = 8;
                }
                error
            });
        }
        if matches!(target, SqlType::Float | SqlType::Real) {
            let f = match self {
                Self::Float(f) => *f,
                Self::Real(f) => f64::from(*f),
                Self::Decimal(d) => d.to_f64(),
                Self::String(s) if s.trim().is_empty() => 0.0,
                // Words such as "nan" and "inf" are no numbers.
                Self::String(s) => s.trim().parse().ok()
                    .filter(|_| !s.contains(['n', 'N'])).map(normal)
                    .ok_or_else(|| SqlError::conversion_failed(s, target.sql_server_name()))?,
                other => other.as_i64()?.ok_or_else(|| overflow(target))? as f64,
            };
            return match target {
                SqlType::Real if (f as f32).is_finite() => Ok(Self::Real(f as f32)),
                SqlType::Float if f.is_finite() => Ok(Self::Float(f)),
                _ => Err(overflow(target)),
            };
        }
        Err(SqlError::conversion_failed(
            &self.to_display_string(),
            target.sql_server_name(),
        ))
    }
}

pub(crate) fn truncate_float(f: f64) -> Result<i64, SqlError> {
    // i64::MAX as f64 rounds up to 2^63, so the upper endpoint is exclusive.
    if (-9223372036854775808.0..9223372036854775808.0).contains(&f) {
        Ok(f as i64)
    } else {
        Err(overflow(&SqlType::BigInt))
    }
}

/// A statement-local sequence. Offset zero denotes the seed on a fresh
/// table. On a populated table the first allocation is one increment later.
#[derive(Clone, Debug)]
pub struct IdentityRange {
    pub ty: SqlType,
    pub base: i64,
    pub increment: i64,
    pub started: bool,
}

impl IdentityRange {
    /// The value that `rows` rows leave in the counter. Rows past the limit of
    /// the type have none, so the last value of the type stays.
    pub fn after(&self, rows: i64) -> Option<i64> {
        let (mut valid, mut invalid) = (0, rows);
        if let Ok(last) = self.at(rows - 1) {
            return Some(last);
        }
        while invalid - valid > 1 {
            let middle = valid + (invalid - valid) / 2;
            if self.at(middle - 1).is_ok() { valid = middle } else { invalid = middle }
        }
        self.at(valid - 1).ok()
    }

    pub fn at(&self, offset: i64) -> Result<i64, SqlError> {
        if offset < 0 {
            return Err(SqlError::internal("Negative identity row offset."));
        }
        // The difference between two valid BIGINTs may exceed i64.
        let steps = i128::from(offset) + i128::from(self.started);
        let wide = i128::from(self.base) + steps * i128::from(self.increment);
        i64::try_from(wide).ok().filter(|&v| {
            self.ty.accepts_integer_storage(v) || matches!(self.ty, SqlType::Decimal { precision, scale: 0 } | SqlType::Numeric { precision, scale: 0 }
                if precision >= 19 || wide.abs() < 10_i128.pow(u32::from(precision)))
        }).ok_or_else(|| SqlError::new(8115, 16, 1, format!(
            "Arithmetic overflow error converting IDENTITY to data type {}.", self.ty.sql_server_name()
        )))
    }
}

impl SqlValue {
    /// Validate before handing a row limit to SQLite, where negative LIMIT
    /// means unlimited. A supplied cardinality denotes TOP PERCENT.
    pub fn top_count(&self, cardinality: Option<i64>) -> Result<i64, SqlError> {
        let invalid = || SqlError::new(127, 15, 1, "A TOP N or FETCH rowcount value may not be negative.");
        let percent_range = || SqlError::new(1031, 15, 1, "Percent values must be between 0 and 100.");
        let non_integer = || SqlError::new(1060, 15, 1, "The number of rows provided for a TOP or FETCH clauses row count parameter must be an integer.");
        if self.is_null() {
            return Err(SqlError::new(1014, 15, 1, "A TOP or FETCH clause contains an invalid value."));
        }
        if cardinality.is_none() && matches!(self, Self::String(_)) {
            return Err(non_integer());
        }
        if let Some(total) = cardinality {
            let percent = match self {
                Self::Real(f) => f64::from(*f),
                Self::Float(f) => *f,
                Self::Decimal(d) => d.to_f64(),
                Self::String(s) => s.trim().parse::<f64>().map_err(|_| percent_range())?,
                _ => self.as_i64()?.ok_or_else(invalid)? as f64,
            };
            if total < 0 || !(0.0..=100.0).contains(&percent) {
                return Err(percent_range());
            }
            if percent == 100.0 || total == 0 {
                return Ok(total);
            }
            if percent.fract() == 0.0 {
                let n = i128::from(total) * i128::from(truncate_float(percent)?);
                return i64::try_from((n + 99) / 100).map_err(|_| invalid());
            }
            return truncate_float((total as f64 * percent / 100.0).ceil()).map(|n| n.min(total));
        }
        let count = match self {
            Self::Float(f) if f.fract() != 0.0 => return Err(non_integer()),
            Self::Real(f) if f.fract() != 0.0 => return Err(non_integer()),
            Self::Decimal(d) if d.unscaled % 10_i128.checked_pow(u32::from(d.scale)).ok_or_else(non_integer)? != 0 =>
                return Err(non_integer()),
            _ => self.as_i64()?.ok_or_else(invalid)?,
        };
        if count < 0 { Err(invalid()) } else { Ok(count) }
    }
}
