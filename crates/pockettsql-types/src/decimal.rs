use std::cmp::Ordering;
use std::fmt;

use crate::error::SqlError;

#[derive(Clone, Copy, Eq)]
#[repr(C, packed(8))]
pub struct SqlDecimal {
    pub unscaled: i128,
    pub scale: u8,
}

impl fmt::Debug for SqlDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let unscaled = self.unscaled;
        let scale = self.scale;
        f.debug_struct("SqlDecimal")
            .field("unscaled", &unscaled)
            .field("scale", &scale)
            .finish()
    }
}

const _: () = assert!(std::mem::size_of::<SqlDecimal>() <= 24);
const _: () = assert!(std::mem::align_of::<SqlDecimal>() <= 8);

fn is_sql_currency_symbol(ch: char) -> bool {
    matches!(
        ch,
        '$' | '¢' | '\\'
            | '£'
            | '¤'
            | '¥'
            | '\u{09F2}'
            | '\u{09F3}'
            | '\u{0AF1}'
            | '\u{0BF9}'
            | '\u{0E3F}'
            | '\u{17DB}'
            | '\u{20A0}'..='\u{20B5}'
            | '\u{FDFC}'
            | '\u{FE69}'
            | '\u{FF04}'
            | '\u{FFE0}'
            | '\u{FFE1}'
            | '\u{FFE5}'
            | '\u{FFE6}'
    )
}

impl SqlDecimal {
    /// DATALENGTH uses a sign byte plus occupied 32-bit magnitude words.
    /// Zero occupies one word. Column and TDS capacity still use precision.
    pub fn data_length(self, scale: u8) -> Result<u32, SqlError> {
        let magnitude = self.rescale(scale)?.unscaled.unsigned_abs();
        let bits = u128::BITS - magnitude.leading_zeros();
        Ok(1 + 4 * bits.div_ceil(32).max(1))
    }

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

        let (mantissa_str, exp_val): (&str, i32) = if let Some(ei) = rest.find(['e', 'E']) {
            let exp_s = &rest[ei + 1..];
            let exp: i32 = exp_s
                .parse()
                .map_err(|_| SqlError::conversion_failed(input, "decimal"))?;
            (&rest[..ei], exp)
        } else {
            (rest, 0)
        };

        let (int_part, frac_part) = match mantissa_str.split_once('.') {
            Some((a, b)) => (a, b),
            None => (mantissa_str, ""),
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
        let mut adj_scale = (frac_part.len() as i32)
            .checked_sub(exp_val)
            .ok_or_else(|| SqlError::conversion_failed(input, "decimal"))?;
        if adj_scale < 0 {
            let mul_zeros = adj_scale.unsigned_abs();
            if mul_zeros > Self::MAX_PRECISION as u32 {
                return Err(SqlError::arithmetic_overflow(format!(
                    "Decimal overflow: {input}"
                )));
            }
            for _ in 0..mul_zeros {
                mag = mag.checked_mul(10).ok_or_else(|| {
                    SqlError::arithmetic_overflow(format!("Decimal overflow: {input}"))
                })?;
            }
            adj_scale = 0;
        } else if adj_scale > Self::MAX_PRECISION as i32 {
            return Err(SqlError::conversion_failed(input, "decimal"));
        }
        let scale = adj_scale as u8;
        let unscaled = if neg { -mag } else { mag };
        Ok(Self { unscaled, scale })
    }

    /// Fixed-scale arithmetic of money and smallmoney. Products round and
    /// quotients drop the remaining digits.
    pub fn money_op(self, rhs: Self, op: char, small: bool) -> Result<Self, SqlError> {
        let (name, limit) = if small { ("smallmoney", i128::from(i32::MAX)) } else { ("money", i128::from(i64::MAX)) };
        let overflow = || SqlError::new(8115, 16, 2, format!(
            "Arithmetic overflow error converting expression to data type {name}."));
        let (a, b) = (self.rescale(4)?.unscaled, rhs.rescale(4)?.unscaled);
        if matches!(op, '/' | '%') && b == 0 {
            return Err(SqlError::divide_by_zero());
        }
        let unscaled = match op {
            '+' => a + b,
            '-' => a - b,
            '*' => {
                let product = a.checked_mul(b).ok_or_else(overflow)?;
                (product + product.signum() * 5_000) / 10_000
            }
            '/' => a.checked_mul(10_000).ok_or_else(overflow)? / b,
            '%' => a % b,
            _ => return Err(SqlError::internal("Invalid money operation.")),
        };
        if unscaled > limit || unscaled < -limit - 1 {
            return Err(overflow());
        }
        Ok(Self { unscaled, scale: 4 })
    }

    pub fn parse_money(input: &str, is_smallmoney: bool) -> Result<Self, SqlError> {
        let s = input.trim();
        if s.is_empty() {
            return Ok(Self::zero(4));
        }
        // Only blanks can stand before a number.
        let leading = input.trim_start_matches(' ').starts_with(char::is_whitespace);
        let mut saw_sign = false;
        let mut saw_currency = false;
        let mut saw_dot = false;
        let mut cleaned = String::with_capacity(s.len());
        let mut saw_digit = false;

        let syntax_err = || {
            if is_smallmoney {
                SqlError::new(293, 16, 0, "Cannot convert char value to smallmoney. The char value has incorrect syntax.")
            } else {
                SqlError::new(235, 16, 0, "Cannot convert a char value to money. The char value has incorrect syntax.")
            }
        };
        if leading {
            return Err(syntax_err());
        }
        let overflow = || {
            if is_smallmoney {
                SqlError::new(294, 16, 0,
                    "The conversion from char data type to smallmoney data type resulted in a smallmoney overflow error.")
            } else {
                SqlError::new(8115, 16, 2, "Arithmetic overflow error converting expression to data type money.")
            }
        };

        for ch in s.chars() {
            if !saw_digit && !saw_dot && ch.is_whitespace() {
                continue;
            }
            if !saw_digit && !saw_dot && !saw_sign && (ch == '-' || ch == '+') {
                saw_sign = true;
                cleaned.push(ch);
                continue;
            }
            if !saw_digit && !saw_dot && !saw_currency && is_sql_currency_symbol(ch) {
                saw_currency = true;
                continue;
            }
            if ch == 'e' || ch == 'E' {
                return Err(syntax_err());
            }
            if ch == '.' {
                if saw_dot {
                    return Err(syntax_err());
                }
                saw_dot = true;
                cleaned.push('.');
                continue;
            }
            if ch == ',' {
                continue;
            }
            if ch.is_ascii_digit() {
                saw_digit = true;
                cleaned.push(ch);
                continue;
            }
            return Err(syntax_err());
        }

        if !saw_digit {
            if cleaned.is_empty() || matches!(cleaned.as_str(), "." | "+" | "-" | "+." | "-.") {
                return Ok(Self::zero(4));
            }
            return Err(syntax_err());
        }

        let parsed = Self::parse(&cleaned).map_err(|e| {
            if e.number == 8115 {
                overflow()
            } else {
                syntax_err()
            }
        })?;
        let d4 = parsed.rescale(4).map_err(|_| overflow())?;
        if is_smallmoney {
            const SM_MIN: i128 = -2_147_483_648;
            const SM_MAX: i128 = 2_147_483_647;
            if d4.unscaled < SM_MIN || d4.unscaled > SM_MAX {
                return Err(overflow());
            }
        } else {
            const M_MIN: i128 = -9_223_372_036_854_775_808;
            const M_MAX: i128 = 9_223_372_036_854_775_807;
            if d4.unscaled < M_MIN || d4.unscaled > M_MAX {
                return Err(overflow());
            }
        }
        Ok(d4)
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

    /// Bound SQL addition. At least one operand fits the output scale:
    /// the operand contributing the widest integral part. Keep any excess
    /// digits of the other operand as a signed remainder until after addition.
    pub fn checked_add_to(self, rhs: Self, precision: u8, scale: u8) -> Result<Self, SqlError> {
        let domain = crate::SqlType::Decimal { precision, scale };
        let (coarse, fine) = if self.scale <= rhs.scale { (self, rhs) } else { (rhs, self) };
        if fine.scale <= scale || coarse.scale > scale {
            return domain.checked_decimal(self.checked_add(rhs)?);
        }
        let overflow = || SqlError::arithmetic_overflow("Decimal addition overflow");
        let factor = 10_i128.checked_pow(u32::from(fine.scale - scale)).ok_or_else(overflow)?;
        let whole = coarse.rescale(scale)?.unscaled
            .checked_add(fine.unscaled / factor).ok_or_else(overflow)?;
        let tail = fine.unscaled % factor;
        // At a tie the sign of the total determines the direction.
        let adjust = tail.abs() > factor / 2 || (tail.abs() == factor / 2
            && (whole == 0 || whole.signum() == tail.signum()));
        let unscaled = if adjust { whole.checked_add(tail.signum()).ok_or_else(overflow)? } else { whole };
        domain.checked_decimal(Self { unscaled, scale })
    }

    pub fn checked_mul(self, rhs: Self) -> Result<Self, SqlError> {
        self.multiply(rhs, None)
    }

    /// Round the full product once, directly to the bound output scale.
    pub fn checked_mul_to(self, rhs: Self, precision: u8, scale: u8) -> Result<Self, SqlError> {
        if !(1..=38).contains(&precision) || scale > precision {
            return Err(SqlError::arithmetic_overflow("Invalid decimal product domain"));
        }
        let product = self.multiply(rhs, Some(scale))?;
        crate::SqlType::Decimal { precision, scale }.checked_decimal(product)
    }

    fn multiply(self, rhs: Self, bound: Option<u8>) -> Result<Self, SqlError> {
        const MAX_DEC: u128 = 99_999_999_999_999_999_999_999_999_999_999_999_999;
        let mut total_scale = self.scale as u16 + rhs.scale as u16;
        let neg = (self.unscaled < 0) ^ (rhs.unscaled < 0);
        let a = self.unscaled.unsigned_abs();
        let b = rhs.unscaled.unsigned_abs();

        // Exact 128x128 -> 256-bit unsigned product (hi, lo).
        let a_lo = a as u64 as u128;
        let a_hi = (a >> 64) as u64 as u128;
        let b_lo = b as u64 as u128;
        let b_hi = (b >> 64) as u64 as u128;
        let p00 = a_lo * b_lo;
        let p01 = a_lo * b_hi;
        let p10 = a_hi * b_lo;
        let p11 = a_hi * b_hi;
        let mid = (p00 >> 64) + (p01 as u64 as u128) + (p10 as u64 as u128);
        let mut lo = (p00 & (u64::MAX as u128)) | (mid << 64);
        let mut hi = p11 + (p01 >> 64) + (p10 >> 64) + (mid >> 64);

        let mut last_rem = 0u64;
        while hi > 0 || lo > MAX_DEC || total_scale > u16::from(bound.unwrap_or(Self::MAX_PRECISION)) {
            if total_scale <= u16::from(bound.unwrap_or(0)) {
                return Err(SqlError::arithmetic_overflow(
                    "Decimal multiplication overflow",
                ));
            }
            let (q_hi, q_lo, rem) = div_u256_by_10(hi, lo);
            hi = q_hi;
            lo = q_lo;
            last_rem = rem;
            total_scale -= 1;
        }
        if last_rem >= 5 {
            if lo < MAX_DEC {
                lo += 1;
            } else if total_scale > 0 && bound.is_none() {
                let (_, q_lo, _) = div_u256_by_10(0, lo);
                lo = q_lo + 1;
                total_scale -= 1;
            } else {
                return Err(SqlError::arithmetic_overflow(
                    "Decimal multiplication overflow",
                ));
            }
        }
        let mag = i128::try_from(lo)
            .map_err(|_| SqlError::arithmetic_overflow("Decimal multiplication overflow"))?;
        let unscaled = if mag == 0 {
            0
        } else if neg {
            -mag
        } else {
            mag
        };
        Ok(Self {
            unscaled,
            scale: total_scale as u8,
        })
    }

    pub fn checked_div(self, rhs: Self) -> Result<Self, SqlError> {
        self.sql_quotient(rhs, 38, self.scale.clamp(6, 18))
    }

    /// Rounded fixed-point division for callers explicitly requesting rounding.
    pub fn checked_div_to(self, rhs: Self, precision: u8, scale: u8) -> Result<Self, SqlError> {
        self.divide_to(rhs, precision, scale, true)
    }

    /// SQL decimal division and AVG discard the remaining fractional digits.
    pub fn sql_quotient(self, rhs: Self, precision: u8, scale: u8) -> Result<Self, SqlError> {
        self.divide_to(rhs, precision, scale, false)
    }

    fn divide_to(self, rhs: Self, precision: u8, scale: u8, round: bool) -> Result<Self, SqlError> {
        if rhs.unscaled == 0 {
            return Err(SqlError::divide_by_zero());
        }
        let overflow = || SqlError::arithmetic_overflow("Decimal division overflow");
        if !(1..=38).contains(&precision) || scale > precision || self.scale > 38 || rhs.scale > 38 {
            return Err(overflow());
        }
        let n = self.unscaled.unsigned_abs();
        let d = rhs.unscaled.unsigned_abs();
        let shift = i32::from(scale) + i32::from(rhs.scale) - i32::from(self.scale);
        let mut q = n / d;
        let mut rem = n % d;
        // Generate only the digits we need. Scaling the entire numerator
        // first can overflow even for two identical 38-digit operands.
        let round_up = if shift < 0 {
            let factor = 10_u128.pow(shift.unsigned_abs());
            let up = q % factor >= factor / 2;
            q /= factor;
            up
        } else {
            for _ in 0..shift {
                let digit = if let Some(t) = rem.checked_mul(10) {
                    rem = t % d;
                    t / d
                } else {
                    // Accumulate 10 * rem modulo d without exceeding u128.
                    let add = rem;
                    rem = 0;
                    let mut digit = 0;
                    for _ in 0..10 {
                        if rem >= d - add {
                            rem -= d - add;
                            digit += 1;
                        } else {
                            rem += add;
                        }
                    }
                    digit
                };
                q = q.checked_mul(10).and_then(|v| v.checked_add(digit)).ok_or_else(overflow)?;
            }
            rem >= d - rem
        };
        q = q.checked_add(u128::from(round && round_up)).ok_or_else(overflow)?;
        if q >= 10_u128.pow(precision.into()) {
            return Err(overflow());
        }
        let magnitude = q as i128;
        let negative = (self.unscaled < 0) != (rhs.unscaled < 0);
        Ok(Self { unscaled: if negative { -magnitude } else { magnitude }, scale })
    }

    pub fn checked_rem(self, rhs: Self) -> Result<Self, SqlError> {
        if rhs.unscaled == 0 {
            return Err(SqlError::divide_by_zero());
        }
        let (a, b, scale) = Self::align(self, rhs)?;
        // Both operands must fit the common scale before remainder,
        // including the 39-digit values still representable by i128.
        if a.unsigned_abs().max(b.unsigned_abs()) >= 10_u128.pow(38) {
            return Err(SqlError::arithmetic_overflow("Decimal remainder overflow"));
        }
        Ok(Self {
            unscaled: a % b,
            scale,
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
        // Align only the lower-scale coefficient. When multiplication
        // overflows, the mathematical product lies strictly outside i128,
        // so its sign alone orders it against any representable coefficient.
        fn scaled_cmp(a: i128, shift: u8, b: i128) -> Ordering {
            if a == 0 {
                return 0.cmp(&b);
            }
            match 10_i128.checked_pow(u32::from(shift)).and_then(|p| a.checked_mul(p)) {
                Some(scaled) => scaled.cmp(&b),
                None => a.cmp(&0),
            }
        }
        let a = self.unscaled;
        let b = other.unscaled;
        match self.scale.cmp(&other.scale) {
            Ordering::Equal => a.cmp(&b),
            Ordering::Less => scaled_cmp(a, other.scale - self.scale, b),
            Ordering::Greater => scaled_cmp(b, self.scale - other.scale, a).reverse(),
        }
    }

    pub fn to_f64(&self) -> f64 {
        let div = 10_f64.powi(self.scale as i32);
        (self.unscaled as f64) / div
    }
}

impl PartialEq for SqlDecimal {
    fn eq(&self, other: &Self) -> bool {
        self.exact_cmp(other).is_eq()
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

fn div_u256_by_10(hi: u128, lo: u128) -> (u128, u128, u64) {
    let limbs = [
        (hi >> 64) as u64,
        hi as u64,
        (lo >> 64) as u64,
        lo as u64,
    ];
    let mut rem: u128 = 0;
    let mut q = [0u64; 4];
    for (idx, limb) in limbs.into_iter().enumerate() {
        let cur = (rem << 64) | (limb as u128);
        q[idx] = (cur / 10) as u64;
        rem = cur % 10;
    }
    let q_hi = ((q[0] as u128) << 64) | (q[1] as u128);
    let q_lo = ((q[2] as u128) << 64) | (q[3] as u128);
    (q_hi, q_lo, rem as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_addition_preserves_ties_across_scale_and_sign_changes() {
        let dec = |s| SqlDecimal::parse(s).unwrap();
        for (whole, fraction, expected) in [
            ("1", "-0.5", "1"), ("-1", "0.5", "-1"), ("1", "0.5", "2"),
            ("1", "-0.6", "0"), ("0", "-0.5", "-1"),
        ] {
            let a = dec(whole);
            let b = dec(fraction).rescale(37).unwrap();
            assert_eq!(a.checked_add_to(b, 38, 0).unwrap().to_string(), expected);
            assert_eq!(b.checked_add_to(a, 38, 0).unwrap().to_string(), expected);
        }
        let a = dec("0.125").rescale(37).unwrap();
        let b = dec("-21.015").rescale(17).unwrap();
        assert_eq!(a.checked_add_to(b, 38, 23).unwrap(), dec("-20.890").rescale(23).unwrap());
    }

    #[test]
    fn decimal_exponent_boundaries() {
        for text in ["1e-2147483648", "1.0e-2147483647", "1e2147483647", "1e-39"] {
            assert!(SqlDecimal::parse(text).is_err(), "{text}");
        }
        assert_eq!(SqlDecimal::parse("1e-38").unwrap().scale, 38);
        assert_eq!(SqlDecimal::parse("1.2e1").unwrap().to_string(), "12");
    }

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
    fn division_rounding_and_limits() {
        let dec = |s: &str| SqlDecimal::parse(s).unwrap();
        let max = dec(&"9".repeat(38));
        assert_eq!(max.checked_div_to(max, 38, 6).unwrap().to_string(), "1.000000");
        assert_eq!(dec(&"8".repeat(38)).checked_div_to(max, 38, 6).unwrap().to_string(), "0.888889");
        assert_eq!(dec("-1.235").checked_div_to(dec("1"), 4, 2).unwrap().to_string(), "-1.24");
        assert_eq!(dec("1").checked_div_to(dec("-8"), 3, 2).unwrap().to_string(), "-0.13");
        assert_eq!(dec("9.995").checked_div_to(dec("1"), 3, 2).unwrap_err().number, 8115);
        assert_eq!(max.checked_div_to(dec("0"), 38, 6).unwrap_err().number, 8134);
    }

    #[test]
    fn decimal_order_all_scale_pairs() {
        // Equalize coefficients by appending digits, independently of i128 arithmetic.
        let max = 10_i128.pow(38) - 1;
        for a in 0..=38 {
            for b in 0..=38 {
                for (x,y) in [(max,1),(max,max-1),(max/10,max),(1,max),(0,0),(10,1)] {
                    let left = format!("{}{x:038}{}", "0".repeat(a), "0".repeat(b));
                    let right = format!("{}{y:038}{}", "0".repeat(b), "0".repeat(a));
                    for sign in [-1,1] {
                        let lhs = SqlDecimal { unscaled: sign*x, scale: a as u8 };
                        let rhs = SqlDecimal { unscaled: sign*y, scale: b as u8 };
                        let expected = if sign > 0 { left.cmp(&right) } else { right.cmp(&left) };
                        assert_eq!(lhs.cmp(&rhs), expected, "{lhs} vs {rhs}");
                        assert_eq!(rhs.cmp(&lhs), expected.reverse());
                        assert_eq!(lhs == rhs, expected.is_eq());
                    }
                }
            }
        }
    }

    #[test]
    fn decimal_avoid_float_precision_loss() {
        let a = SqlDecimal::parse("0.1").unwrap();
        let b = SqlDecimal::parse("0.2").unwrap();
        let c = a.checked_add(b).unwrap();
        assert_eq!(c, SqlDecimal::parse("0.3").unwrap());
    }

    #[test]
    fn decimal_layout_and_debug() {
        assert_eq!(std::mem::size_of::<SqlDecimal>(), 24);
        assert_eq!(std::mem::align_of::<SqlDecimal>(), 8);
        let d = SqlDecimal::new(-12345, 2).unwrap();
        assert_eq!(format!("{d:?}"), "SqlDecimal { unscaled: -12345, scale: 2 }");
    }

    #[test]
    fn decimal_256bit_mul_large_38_digit_without_spurious_overflow() {
        let big = SqlDecimal::parse("99999999999999999999999999999999999.000").unwrap();
        let one = SqlDecimal::parse("1.000").unwrap();
        let prod = big.checked_mul(one).unwrap();
        assert_eq!(prod, big);

        let max_int = SqlDecimal::parse("99999999999999999999999999999999999999").unwrap();
        let ten = SqlDecimal::parse("10").unwrap();
        assert_eq!(max_int.checked_mul(ten).unwrap_err().number, 8115);
    }
}
