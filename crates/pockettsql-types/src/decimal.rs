use std::cmp::Ordering;
use std::fmt;

use crate::error::SqlError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlDecimal {
    pub unscaled: i128,
    pub scale: u8,
}

impl SqlDecimal {
    pub const MAX_PRECISION: u8 = 38;

    pub fn new(unscaled: i128, scale: u8) -> Result<Self, SqlError> {
        if scale > Self::MAX_PRECISION {
            return Err(SqlError::arithmetic_overflow(format!(
                "Decimal scale {scale} exceeds maximum precision 38"
            )));
        }
        Ok(Self { unscaled, scale })
    }

    pub fn zero(scale: u8) -> Self {
        Self {
            unscaled: 0,
            scale: scale.min(Self::MAX_PRECISION),
        }
    }

    pub fn from_i64(v: i64) -> Self {
        Self {
            unscaled: v as i128,
            scale: 0,
        }
    }

    pub fn parse(input: &str) -> Result<Self, SqlError> {
        let s = input.trim();
        if s.is_empty() {
            return Err(SqlError::conversion_failed(input, "decimal"));
        }

        let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r)
        } else {
            (false, s)
        };

        if rest.is_empty() {
            return Err(SqlError::conversion_failed(input, "decimal"));
        }

        let (int_part, frac_part) = match rest.split_once('.') {
            Some((a, b)) => (a, b),
            None => (rest, ""),
        };

        if int_part.is_empty() && frac_part.is_empty() {
            return Err(SqlError::conversion_failed(input, "decimal"));
        }
        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(SqlError::conversion_failed(input, "decimal"));
        }
        if frac_part.len() > Self::MAX_PRECISION as usize {
            return Err(SqlError::conversion_failed(input, "decimal"));
        }

        let scale = frac_part.len() as u8;
        let mut mag: i128 = 0;
        for &b in int_part.as_bytes().iter().chain(frac_part.as_bytes()) {
            let d = (b - b'0') as i128;
            mag = mag
                .checked_mul(10)
                .and_then(|v| v.checked_add(d))
                .ok_or_else(|| {
                    SqlError::arithmetic_overflow(format!("Decimal overflow: {input}"))
                })?;
        }
        let unscaled = if neg { -mag } else { mag };
        Ok(Self { unscaled, scale })
    }

    pub fn rescale(self, target_scale: u8) -> Result<Self, SqlError> {
        if target_scale > Self::MAX_PRECISION {
            return Err(SqlError::arithmetic_overflow("Decimal scale exceeds 38"));
        }
        match target_scale.cmp(&self.scale) {
            Ordering::Equal => Ok(self),
            Ordering::Greater => {
                let diff = (target_scale - self.scale) as u32;
                let factor = 10_i128
                    .checked_pow(diff)
                    .ok_or_else(|| SqlError::arithmetic_overflow("Decimal rescale overflow"))?;
                let unscaled = self
                    .unscaled
                    .checked_mul(factor)
                    .ok_or_else(|| SqlError::arithmetic_overflow("Decimal rescale overflow"))?;
                Ok(Self {
                    unscaled,
                    scale: target_scale,
                })
            }
            Ordering::Less => {
                let diff = (self.scale - target_scale) as u32;
                let factor = 10_i128
                    .checked_pow(diff)
                    .ok_or_else(|| SqlError::arithmetic_overflow("Decimal rescale overflow"))?;
                // Round half away from zero (SQL Server standard)
                let q = self.unscaled / factor;
                let r = self.unscaled % factor;
                let half = factor / 2;
                let rounded = if r.abs() >= half {
                    if self.unscaled >= 0 { q + 1 } else { q - 1 }
                } else {
                    q
                };
                Ok(Self {
                    unscaled: rounded,
                    scale: target_scale,
                })
            }
        }
    }

    pub fn align(a: Self, b: Self) -> Result<(i128, i128, u8), SqlError> {
        let scale = a.scale.max(b.scale);
        let ra = a.rescale(scale)?;
        let rb = b.rescale(scale)?;
        Ok((ra.unscaled, rb.unscaled, scale))
    }

    pub fn checked_add(self, rhs: Self) -> Result<Self, SqlError> {
        let (a, b, scale) = Self::align(self, rhs)?;
        let unscaled = a
            .checked_add(b)
            .ok_or_else(|| SqlError::arithmetic_overflow("Decimal addition overflow"))?;
        Ok(Self { unscaled, scale })
    }

    pub fn checked_sub(self, rhs: Self) -> Result<Self, SqlError> {
        let (a, b, scale) = Self::align(self, rhs)?;
        let unscaled = a
            .checked_sub(b)
            .ok_or_else(|| SqlError::arithmetic_overflow("Decimal subtraction overflow"))?;
        Ok(Self { unscaled, scale })
    }

    pub fn checked_mul(self, rhs: Self) -> Result<Self, SqlError> {
        let total_scale = self.scale as u16 + rhs.scale as u16;
        let prod = self
            .unscaled
            .checked_mul(rhs.unscaled)
            .ok_or_else(|| SqlError::arithmetic_overflow("Decimal multiplication overflow"))?;
        if total_scale <= Self::MAX_PRECISION as u16 {
            Ok(Self {
                unscaled: prod,
                scale: total_scale as u8,
            })
        } else {
            let excess = (total_scale - Self::MAX_PRECISION as u16) as u32;
            let div = 10_i128
                .checked_pow(excess)
                .ok_or_else(|| SqlError::arithmetic_overflow("Decimal multiplication overflow"))?;
            Ok(Self {
                unscaled: prod / div,
                scale: Self::MAX_PRECISION,
            })
        }
    }

    pub fn checked_div(self, rhs: Self) -> Result<Self, SqlError> {
        if rhs.unscaled == 0 {
            return Err(SqlError::divide_by_zero());
        }
        // SQL Server keeps at least scale 6 for division when possible
        let target_scale = self.scale.clamp(6, 18);
        let shift = target_scale as i32 + rhs.scale as i32 - self.scale as i32;
        let scaled_num = if shift >= 0 {
            let factor = 10_i128
                .checked_pow(shift as u32)
                .ok_or_else(|| SqlError::arithmetic_overflow("Decimal division overflow"))?;
            self.unscaled
                .checked_mul(factor)
                .ok_or_else(|| SqlError::arithmetic_overflow("Decimal division overflow"))?
        } else {
            let factor = 10_i128
                .checked_pow((-shift) as u32)
                .ok_or_else(|| SqlError::arithmetic_overflow("Decimal division overflow"))?;
            self.unscaled / factor
        };
        Ok(Self {
            unscaled: scaled_num / rhs.unscaled,
            scale: target_scale,
        })
    }

    pub fn checked_neg(self) -> Result<Self, SqlError> {
        let unscaled = self
            .unscaled
            .checked_neg()
            .ok_or_else(|| SqlError::arithmetic_overflow("Decimal negation overflow"))?;
        Ok(Self {
            unscaled,
            scale: self.scale,
        })
    }

    pub fn exact_cmp(&self, other: &Self) -> Ordering {
        if self.scale == other.scale {
            return self.unscaled.cmp(&other.unscaled);
        }
        if let Ok((a, b, _)) = Self::align(*self, *other) {
            a.cmp(&b)
        } else {
            let sa = self.unscaled.signum();
            let sb = other.unscaled.signum();
            sa.cmp(&sb)
        }
    }

    pub fn to_f64(&self) -> f64 {
        let div = 10_f64.powi(self.scale as i32);
        (self.unscaled as f64) / div
    }
}

impl Ord for SqlDecimal {
    fn cmp(&self, other: &Self) -> Ordering {
        self.exact_cmp(other)
    }
}

impl PartialOrd for SqlDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SqlDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let neg = self.unscaled < 0;
        let abs = self.unscaled.unsigned_abs();
        if self.scale == 0 {
            if neg {
                write!(f, "-{abs}")
            } else {
                write!(f, "{abs}")
            }
        } else {
            let pow = 10_u128.pow(self.scale as u32);
            let int_part = abs / pow;
            let frac_part = abs % pow;
            let width = self.scale as usize;
            if neg {
                write!(f, "-{int_part}.{frac_part:0width$}")
            } else {
                write!(f, "{int_part}.{frac_part:0width$}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_parse_format_and_arith() {
        let a = SqlDecimal::parse("123.45").unwrap();
        let b = SqlDecimal::parse("0.550").unwrap();
        let sum = a.checked_add(b).unwrap();
        assert_eq!(sum.to_string(), "124.000");
        assert_eq!(
            SqlDecimal::parse("124").unwrap().cmp(&sum),
            Ordering::Equal
        );

        let neg = SqlDecimal::parse("-0.05").unwrap();
        assert_eq!(neg.to_string(), "-0.05");

        let prod = SqlDecimal::parse("12.34")
            .unwrap()
            .checked_mul(SqlDecimal::parse("2.5").unwrap())
            .unwrap();
        assert_eq!(prod.to_string(), "30.850");

        let div = SqlDecimal::parse("1")
            .unwrap()
            .checked_div(SqlDecimal::parse("3").unwrap())
            .unwrap();
        assert_eq!(div.to_string(), "0.333333");
    }

    #[test]
    fn decimal_avoid_float_precision_loss() {
        let a = SqlDecimal::parse("0.1").unwrap();
        let b = SqlDecimal::parse("0.2").unwrap();
        let c = a.checked_add(b).unwrap();
        assert_eq!(c, SqlDecimal::parse("0.3").unwrap());
    }
}
